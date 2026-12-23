use std::{
    collections::HashMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use agent_supervisor_process::route::{
    Agent, CandidateEvaluation, CandidateStatus, CodexbarRunner, CommandOutput, GuardStatus,
    GuardWindow, Provider, RouteDecision, RunnerError, SystemCodexbarRunner, route_with_runner,
};

mod support;
use serde_json::{Value, json};

const CODEX_USAGE_OK: &str = include_str!("fixtures/codexbar/codex_usage_ok.json");
const ANTIGRAVITY_USAGE_OK: &str = include_str!("fixtures/codexbar/antigravity_usage_ok.json");
const CURSOR_USAGE_OK: &str = include_str!("fixtures/codexbar/cursor_usage_ok.json");
const CODEX_USAGE_ERROR: &str = include_str!("fixtures/codexbar/codex_usage_error.json");
const CODEX_GUARD_OK: &str = include_str!("fixtures/codexbar/codex_guard_ok.json");
const CODEX_GUARD_UNAVAILABLE: &str =
    include_str!("fixtures/codexbar/codex_guard_unavailable.json");
const ANTIGRAVITY_GUARD_OK: &str = include_str!("fixtures/codexbar/antigravity_guard_ok.json");
const CURSOR_GUARD_SESSION_OK: &str =
    include_str!("fixtures/codexbar/cursor_guard_session_ok.json");
const CURSOR_GUARD_WEEKLY_OK: &str = include_str!("fixtures/codexbar/cursor_guard_weekly_ok.json");

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Usage(Provider),
    Guard(Provider, GuardWindow),
}

struct FakeRunner {
    usage: HashMap<Provider, Result<CommandOutput, RunnerError>>,
    guard: HashMap<(Provider, GuardWindow), Result<CommandOutput, RunnerError>>,
    calls: Mutex<Vec<Call>>,
}

impl FakeRunner {
    fn all_ok() -> Self {
        let mut usage = HashMap::new();
        usage.insert(Provider::Codex, Ok(ok_output(CODEX_USAGE_OK)));
        usage.insert(Provider::Antigravity, Ok(ok_output(ANTIGRAVITY_USAGE_OK)));
        usage.insert(Provider::Cursor, Ok(ok_output(CURSOR_USAGE_OK)));

        let mut guard = HashMap::new();
        guard.insert(
            (Provider::Codex, GuardWindow::Weekly),
            Ok(ok_output(CODEX_GUARD_OK)),
        );
        guard.insert(
            (Provider::Antigravity, GuardWindow::Session),
            Ok(ok_output(ANTIGRAVITY_GUARD_OK)),
        );
        guard.insert(
            (Provider::Cursor, GuardWindow::Session),
            Ok(ok_output(CURSOR_GUARD_SESSION_OK)),
        );
        guard.insert(
            (Provider::Cursor, GuardWindow::Weekly),
            Ok(ok_output(CURSOR_GUARD_WEEKLY_OK)),
        );

        Self {
            usage,
            guard,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn set_usage(&mut self, provider: Provider, result: Result<CommandOutput, RunnerError>) {
        self.usage.insert(provider, result);
    }

    fn set_guard(
        &mut self,
        provider: Provider,
        window: GuardWindow,
        result: Result<CommandOutput, RunnerError>,
    ) {
        self.guard.insert((provider, window), result);
    }

    fn recorded_calls(&self) -> Result<Vec<Call>, Box<dyn Error>> {
        let guard = self
            .calls
            .lock()
            .map_err(|_| "mutex poisoned while reading calls")?;
        Ok(guard.clone())
    }
}

impl CodexbarRunner for FakeRunner {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(Call::Usage(provider));
        }
        self.usage.get(&provider).cloned().unwrap_or_else(|| {
            Err(RunnerError::SpawnFailed(format!(
                "missing fake usage for {provider}"
            )))
        })
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(Call::Guard(provider, window));
        }
        self.guard
            .get(&(provider, window))
            .cloned()
            .unwrap_or_else(|| {
                Err(RunnerError::SpawnFailed(format!(
                    "missing fake guard for {provider}/{window}"
                )))
            })
    }
}

fn ok_output(stdout: impl Into<String>) -> CommandOutput {
    CommandOutput {
        exit_code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

fn exit_output(code: i32, stdout: impl Into<String>) -> CommandOutput {
    CommandOutput {
        exit_code: Some(code),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

fn eval_at(decision: &RouteDecision, index: usize) -> Result<&CandidateEvaluation, Box<dyn Error>> {
    decision
        .evaluations
        .get(index)
        .ok_or_else(|| format!("missing evaluation at index {index}").into())
}

fn first_usage_mut(
    root: &mut Value,
) -> Result<&mut serde_json::Map<String, Value>, Box<dyn Error>> {
    root.as_array_mut()
        .and_then(|arr| arr.first_mut())
        .and_then(|entry| entry.get_mut("usage"))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "fixture must be a non-empty array with an object `usage`".into())
}

fn set_codex_weekly(percent: Value) -> Result<String, Box<dyn Error>> {
    let mut parsed: Value = serde_json::from_str(CODEX_USAGE_OK)?;
    let usage = first_usage_mut(&mut parsed)?;
    let secondary = usage
        .get_mut("secondary")
        .and_then(Value::as_object_mut)
        .ok_or("codex fixture missing `usage.secondary`")?;
    secondary.insert("usedPercent".to_owned(), percent);
    Ok(serde_json::to_string(&parsed)?)
}

fn set_antigravity_windows(
    gemini_5h: Option<Value>,
    gemini_weekly: Option<Value>,
) -> Result<String, Box<dyn Error>> {
    let mut parsed: Value = serde_json::from_str(ANTIGRAVITY_USAGE_OK)?;
    let usage = first_usage_mut(&mut parsed)?;
    let extras = usage
        .get_mut("extraRateWindows")
        .and_then(Value::as_array_mut)
        .ok_or("extraRateWindows must be an array")?;
    extras.retain(|entry| {
        let id = entry.get("id").and_then(Value::as_str);
        !matches!(
            id,
            Some("antigravity-quota-summary-gemini-5h" | "antigravity-quota-summary-gemini-weekly")
        )
    });
    if let Some(value) = gemini_5h {
        extras.push(json!({
            "id": "antigravity-quota-summary-gemini-5h",
            "title": "Gemini 5-hour",
            "window": { "usedPercent": value, "windowMinutes": 300 }
        }));
    }
    if let Some(value) = gemini_weekly {
        extras.push(json!({
            "id": "antigravity-quota-summary-gemini-weekly",
            "title": "Gemini weekly",
            "window": { "usedPercent": value, "windowMinutes": 10080 }
        }));
    }
    Ok(serde_json::to_string(&parsed)?)
}

fn set_cursor_windows(
    total: Option<Value>,
    cursor: Option<Value>,
    third_party: Option<Value>,
) -> Result<String, Box<dyn Error>> {
    let mut parsed: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    let usage = first_usage_mut(&mut parsed)?;
    match total {
        Some(v) => {
            usage.insert("primary".to_owned(), json!({ "usedPercent": v }));
        }
        None => {
            usage.remove("primary");
        }
    }
    match cursor {
        Some(v) => {
            usage.insert("secondary".to_owned(), json!({ "usedPercent": v }));
        }
        None => {
            usage.remove("secondary");
        }
    }
    match third_party {
        Some(v) => {
            usage.insert("tertiary".to_owned(), json!({ "usedPercent": v }));
        }
        None => {
            usage.remove("tertiary");
        }
    }
    Ok(serde_json::to_string(&parsed)?)
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agent-supervisor-route-{prefix}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_executable(dir: &Path, name: &str, script: &str) -> Result<PathBuf, Box<dyn Error>> {
    let path = dir.join(name);
    support::write_executable(&path, script)?;
    Ok(path)
}

#[path = "route/selection.rs"]
mod selection;

#[test]
fn cli_route_json_executes_codexbar_without_fail_open_and_returns_selected_agent()
-> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("cli-ok")?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codexbar");
    let log_file = temp.path().join("invocations.log");

    let script = format!(
        r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "--fail-open" ]; then
    echo "forbidden --fail-open flag" >&2
    exit 99
  fi
done
printf '%s\n' "$*" >> "{log}"
sub="$1"
shift
provider=""
window=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --provider) provider="$2"; shift 2 ;;
    --window) window="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ "$sub" = "usage" ]; then
  case "$provider" in
    codex) cat "{fixtures}/codex_usage_ok.json"; exit 0 ;;
    antigravity) cat "{fixtures}/antigravity_usage_ok.json"; exit 0 ;;
    cursor) cat "{fixtures}/cursor_usage_ok.json"; exit 0 ;;
  esac
elif [ "$sub" = "guard" ]; then
  case "$provider:$window" in
    codex:weekly) cat "{fixtures}/codex_guard_ok.json"; exit 0 ;;
    antigravity:session) cat "{fixtures}/antigravity_guard_ok.json"; exit 0 ;;
    cursor:session) cat "{fixtures}/cursor_guard_session_ok.json"; exit 0 ;;
    cursor:weekly) cat "{fixtures}/cursor_guard_weekly_ok.json"; exit 0 ;;
  esac
fi
exit 1
"#,
        log = log_file.display(),
        fixtures = fixtures.display()
    );
    write_executable(temp.path(), "codexbar", &script)?;

    let path_env = format!("{}:/usr/bin:/bin", temp.path().display());
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["route", "--json"])
        .env("PATH", &path_env)
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let decision: RouteDecision = serde_json::from_slice(&output.stdout)?;
    assert_eq!(decision.agent, Agent::Codex);
    assert_eq!(decision.provider, Some(Provider::Codex));
    assert_eq!(decision.command, Some(vec!["codex".to_owned()]));

    let plain_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("route")
        .env("PATH", &path_env)
        .output()?;
    assert!(plain_output.status.success());
    assert!(plain_output.stderr.is_empty());
    assert_eq!(plain_output.stdout, b"codex\n");

    let logged = fs::read_to_string(&log_file)?;
    assert!(!logged.contains("--fail-open"));
    assert!(logged.contains("usage --provider codex --json"));
    assert!(logged.contains("guard --provider codex --window weekly --min-remaining 10 --json"));
    Ok(())
}

#[test]
fn cli_route_json_returns_none_when_codexbar_exits_nonzero_with_valid_stdout_or_is_missing()
-> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("cli-fail")?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codexbar");

    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "usage" ]; then
  cat "{fixtures}/codex_usage_ok.json"
  exit 1
fi
exit 69
"#,
        fixtures = fixtures.display()
    );
    write_executable(temp.path(), "codexbar", &script)?;

    let path_env = format!("{}:/usr/bin:/bin", temp.path().display());
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["route", "--json"])
        .env("PATH", &path_env)
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let decision: RouteDecision = serde_json::from_slice(&output.stdout)?;
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.provider, None);
    assert_eq!(decision.command, None);

    let empty_dir = TempDirGuard::new("cli-empty-path")?;
    let missing_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["route", "--json"])
        .env("PATH", empty_dir.path())
        .output()?;

    assert!(missing_output.status.success());
    assert!(missing_output.stderr.is_empty());
    let missing_decision: RouteDecision = serde_json::from_slice(&missing_output.stdout)?;
    assert_eq!(missing_decision.agent, Agent::None);
    assert_eq!(missing_decision.command, None);
    Ok(())
}

#[test]
fn system_runner_bounds_wait_and_kills_unresponsive_codexbar() -> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("runner-timeout")?;
    let bin = write_executable(temp.path(), "codexbar", "#!/bin/sh\nexec sleep 30\n")?;
    let runner = SystemCodexbarRunner::with_program(bin).with_timeout(Duration::from_millis(150));

    let started = Instant::now();
    let decision = route_with_runner(&runner);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "timeout bound exceeded: {:?}",
        started.elapsed()
    );
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.command, None);
    assert_eq!(decision.evaluations.len(), 3);
    for eval in &decision.evaluations {
        assert_eq!(eval.status, CandidateStatus::Unavailable);
        assert!(
            eval.reason
                .as_deref()
                .is_some_and(|reason| reason.contains("timed out")),
            "expected timeout reason, got {:?}",
            eval.reason
        );
    }
    Ok(())
}
