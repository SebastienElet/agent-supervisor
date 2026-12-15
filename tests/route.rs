use std::{
    collections::HashMap,
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use agent_supervisor::route::{
    Agent, CandidateEvaluation, CandidateStatus, CodexbarRunner, CommandOutput, GuardStatus,
    GuardWindow, Provider, RouteDecision, RunnerError, SystemCodexbarRunner, route_with_runner,
};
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
    fs::write(&path, script)?;
    let mut perms = fs::metadata(&path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms)?;
    Ok(path)
}

#[test]
fn selects_codex_first_when_all_recorded_quotas_are_under_90() -> Result<(), Box<dyn Error>> {
    let runner = FakeRunner::all_ok();
    let decision = route_with_runner(&runner);

    assert_eq!(decision.agent, Agent::Codex);
    assert_eq!(decision.provider, Some(Provider::Codex));
    assert_eq!(decision.command, Some(vec!["codex".to_owned()]));
    assert_eq!(decision.evaluations.len(), 1);
    assert_eq!(eval_at(&decision, 0)?.status, CandidateStatus::Eligible);
    assert_eq!(
        runner.recorded_calls()?,
        vec![
            Call::Usage(Provider::Codex),
            Call::Guard(Provider::Codex, GuardWindow::Weekly),
        ]
    );
    Ok(())
}

#[test]
fn falls_back_from_codex_to_agy_then_grok_and_finally_none() -> Result<(), Box<dyn Error>> {
    let mut runner = FakeRunner::all_ok();
    runner.set_usage(
        Provider::Codex,
        Ok(ok_output(set_codex_weekly(json!(90.0))?)),
    );

    let agy_decision = route_with_runner(&runner);
    assert_eq!(agy_decision.agent, Agent::Agy);
    assert_eq!(agy_decision.provider, Some(Provider::Antigravity));
    assert_eq!(
        agy_decision.command,
        Some(vec![
            "agy".to_owned(),
            "--model".to_owned(),
            "gemini-4-neon-high".to_owned(),
        ])
    );
    assert_eq!(agy_decision.evaluations.len(), 2);
    assert_eq!(
        eval_at(&agy_decision, 0)?.status,
        CandidateStatus::QuotaExceeded
    );
    assert_eq!(eval_at(&agy_decision, 1)?.status, CandidateStatus::Eligible);

    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(
            Some(json!(10.0)),
            Some(json!(90.0)),
        )?)),
    );
    let grok_decision = route_with_runner(&runner);
    assert_eq!(grok_decision.agent, Agent::Grok);
    assert_eq!(grok_decision.provider, Some(Provider::Cursor));
    assert_eq!(
        grok_decision.command,
        Some(vec![
            "cursor-agent".to_owned(),
            "--model".to_owned(),
            "grok-4.7".to_owned(),
        ])
    );
    assert_eq!(grok_decision.evaluations.len(), 3);
    assert_eq!(
        eval_at(&grok_decision, 2)?.status,
        CandidateStatus::Eligible
    );

    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(
            Some(json!(90.0)),
            Some(json!(5.0)),
        )?)),
    );
    assert_eq!(route_with_runner(&runner).agent, Agent::Grok);

    runner.set_usage(
        Provider::Cursor,
        Ok(ok_output(set_cursor_windows(
            Some(json!(10.0)),
            Some(json!(10.0)),
            Some(json!(90.0)),
        )?)),
    );
    let none_decision = route_with_runner(&runner);
    assert_eq!(none_decision.agent, Agent::None);
    assert_eq!(none_decision.provider, None);
    assert_eq!(none_decision.command, None);
    assert_eq!(none_decision.evaluations.len(), 3);
    assert_eq!(
        eval_at(&none_decision, 2)?.status,
        CandidateStatus::QuotaExceeded
    );
    Ok(())
}

#[test]
fn enforces_strict_under_90_percent_boundary_on_all_windows() -> Result<(), Box<dyn Error>> {
    let mut runner = FakeRunner::all_ok();
    runner.set_usage(
        Provider::Codex,
        Ok(ok_output(set_codex_weekly(json!(89.99))?)),
    );
    runner.set_guard(
        Provider::Codex,
        GuardWindow::Weekly,
        Ok(ok_output(
            json!({
                "provider": "codex",
                "window": "weekly",
                "minimumRemainingPercent": 10,
                "remainingPercent": 10.01,
                "decision": "ok",
                "unavailableReason": null,
                "exitCode": 0
            })
            .to_string(),
        )),
    );
    assert_eq!(route_with_runner(&runner).agent, Agent::Codex);

    runner.set_usage(
        Provider::Codex,
        Ok(ok_output(set_codex_weekly(json!(90.0))?)),
    );
    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(
            Some(json!(89.99)),
            Some(json!(89.99)),
        )?)),
    );
    runner.set_guard(
        Provider::Antigravity,
        GuardWindow::Session,
        Ok(ok_output(
            json!({
                "provider": "antigravity",
                "window": "session",
                "minimumRemainingPercent": 10,
                "remainingPercent": 10.01,
                "decision": "ok",
                "unavailableReason": null,
                "exitCode": 0
            })
            .to_string(),
        )),
    );
    assert_eq!(route_with_runner(&runner).agent, Agent::Agy);

    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(
            Some(json!(90.0)),
            Some(json!(10.0)),
        )?)),
    );
    for (total, cursor, third) in [
        (json!(90.0), json!(10.0), json!(10.0)),
        (json!(10.0), json!(90.0), json!(10.0)),
        (json!(10.0), json!(10.0), json!(90.0)),
    ] {
        runner.set_usage(
            Provider::Cursor,
            Ok(ok_output(set_cursor_windows(
                Some(total),
                Some(cursor),
                Some(third),
            )?)),
        );
        let decision = route_with_runner(&runner);
        assert_eq!(decision.agent, Agent::None);
        assert_eq!(decision.command, None);
    }
    Ok(())
}

#[test]
fn rejects_error_field_empty_json_invalid_types_and_missing_windows() -> Result<(), Box<dyn Error>>
{
    let mut runner = FakeRunner::all_ok();
    runner.set_usage(Provider::Codex, Ok(ok_output(CODEX_USAGE_ERROR)));
    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(Some(json!(10.0)), None)?)),
    );
    runner.set_usage(
        Provider::Cursor,
        Ok(ok_output(set_cursor_windows(
            Some(json!(10.0)),
            Some(json!(10.0)),
            None,
        )?)),
    );

    let decision = route_with_runner(&runner);
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.command, None);
    assert_eq!(decision.evaluations.len(), 3);
    for eval in &decision.evaluations {
        assert_eq!(eval.status, CandidateStatus::Unavailable);
    }

    let mut dup_agy: Value = serde_json::from_str(ANTIGRAVITY_USAGE_OK)?;
    let extras = first_usage_mut(&mut dup_agy)?
        .get_mut("extraRateWindows")
        .and_then(Value::as_array_mut)
        .ok_or("extraRateWindows must be an array")?;
    extras.push(json!({
        "id": "antigravity-quota-summary-gemini-5h",
        "title": "Duplicate Gemini 5-hour",
        "window": { "usedPercent": 5.0, "windowMinutes": 300 }
    }));

    let bad_codex_payloads = [
        String::new(),
        "   \n".to_owned(),
        "{not json".to_owned(),
        "[]".to_owned(),
        "{}".to_owned(),
        json!([{"provider": "cursor", "usage": {"secondary": {"usedPercent": 10}}}]).to_string(),
        json!([{"provider": "codex", "error": null, "usage": {"secondary": {"usedPercent": 10}}}])
            .to_string(),
        set_codex_weekly(json!("14"))?,
        set_codex_weekly(json!(-1.0))?,
        set_codex_weekly(json!(null))?,
    ];
    for payload in bad_codex_payloads {
        let mut r = FakeRunner::all_ok();
        r.set_usage(Provider::Codex, Ok(ok_output(payload)));
        r.set_usage(Provider::Antigravity, Ok(ok_output(dup_agy.to_string())));
        r.set_usage(Provider::Cursor, Ok(ok_output("[]")));
        let d = route_with_runner(&r);
        assert_eq!(d.agent, Agent::None);
        assert_eq!(d.command, None);
        assert_eq!(eval_at(&d, 0)?.status, CandidateStatus::Unavailable);
        assert_eq!(eval_at(&d, 1)?.status, CandidateStatus::Unavailable);
        assert_eq!(eval_at(&d, 2)?.status, CandidateStatus::Unavailable);
    }
    Ok(())
}

#[test]
fn rejects_nonzero_exit_code_even_when_stdout_contains_valid_quota_json() {
    let mut runner = FakeRunner::all_ok();
    runner.set_usage(Provider::Codex, Ok(exit_output(1, CODEX_USAGE_OK)));
    runner.set_usage(
        Provider::Antigravity,
        Ok(exit_output(1, ANTIGRAVITY_USAGE_OK)),
    );
    runner.set_usage(Provider::Cursor, Ok(exit_output(69, CURSOR_USAGE_OK)));

    let decision = route_with_runner(&runner);
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.command, None);
    assert_eq!(decision.evaluations.len(), 3);
    for eval in &decision.evaluations {
        assert_eq!(eval.status, CandidateStatus::Unavailable);
        assert!(eval.guard.is_none());
    }
}

#[test]
fn guard_cross_check_rejects_exit_69_and_exit_1() -> Result<(), Box<dyn Error>> {
    let mut runner = FakeRunner::all_ok();
    runner.set_guard(
        Provider::Codex,
        GuardWindow::Weekly,
        Ok(exit_output(69, CODEX_GUARD_UNAVAILABLE)),
    );
    runner.set_guard(
        Provider::Antigravity,
        GuardWindow::Session,
        Ok(exit_output(
            1,
            json!({
                "provider": "antigravity",
                "window": "session",
                "minimumRemainingPercent": 10,
                "remainingPercent": 5.0,
                "decision": "block",
                "unavailableReason": null,
                "exitCode": 1
            })
            .to_string(),
        )),
    );
    runner.set_guard(
        Provider::Cursor,
        GuardWindow::Weekly,
        Ok(exit_output(
            69,
            json!({
                "provider": "cursor",
                "window": "weekly",
                "minimumRemainingPercent": 10,
                "remainingPercent": null,
                "decision": "unknown",
                "unavailableReason": "timeout",
                "exitCode": 69
            })
            .to_string(),
        )),
    );

    let decision = route_with_runner(&runner);
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.command, None);
    assert_eq!(eval_at(&decision, 0)?.status, CandidateStatus::Unavailable);
    assert_eq!(
        eval_at(&decision, 0)?.guard.as_ref().map(|g| g.status),
        Some(GuardStatus::Unavailable)
    );
    assert_eq!(
        eval_at(&decision, 1)?.status,
        CandidateStatus::QuotaExceeded
    );
    assert_eq!(
        eval_at(&decision, 1)?.guard.as_ref().map(|g| g.status),
        Some(GuardStatus::InsufficientQuota)
    );
    assert_eq!(eval_at(&decision, 2)?.status, CandidateStatus::Unavailable);
    assert_eq!(
        eval_at(&decision, 2)?.guard.as_ref().map(|g| g.status),
        Some(GuardStatus::Unavailable)
    );
    Ok(())
}

#[test]
fn guard_cross_check_rejects_boundary_remaining_and_non_ok_json() -> Result<(), Box<dyn Error>> {
    let mut boundary_runner = FakeRunner::all_ok();
    boundary_runner.set_guard(
        Provider::Codex,
        GuardWindow::Weekly,
        Ok(ok_output(
            json!({
                "provider": "codex",
                "window": "weekly",
                "minimumRemainingPercent": 10,
                "remainingPercent": 10.0,
                "decision": "ok",
                "unavailableReason": null,
                "exitCode": 0
            })
            .to_string(),
        )),
    );
    let boundary_decision = route_with_runner(&boundary_runner);
    assert_eq!(boundary_decision.agent, Agent::Agy);
    assert_eq!(
        eval_at(&boundary_decision, 0)?.status,
        CandidateStatus::QuotaExceeded
    );

    let mut bad_guard_runner = FakeRunner::all_ok();
    bad_guard_runner.set_guard(
        Provider::Codex,
        GuardWindow::Weekly,
        Ok(ok_output(
            json!({
                "provider": "codex",
                "window": "weekly",
                "minimumRemainingPercent": 10,
                "remainingPercent": 86,
                "decision": "unknown",
                "unavailableReason": "stale",
                "exitCode": 0
            })
            .to_string(),
        )),
    );
    let bad_guard_decision = route_with_runner(&bad_guard_runner);
    assert_eq!(bad_guard_decision.agent, Agent::Agy);
    assert_eq!(
        eval_at(&bad_guard_decision, 0)?.status,
        CandidateStatus::Unavailable
    );
    Ok(())
}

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
