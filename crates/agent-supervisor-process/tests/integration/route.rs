use std::{
    collections::HashMap,
    error::Error,
    sync::Mutex,
    time::{Duration, Instant},
};

use agent_supervisor_process::route::{
    Agent, CandidateEvaluation, CandidateStatus, CodexbarRunner, CommandOutput, GuardStatus,
    GuardWindow, Provider, RouteDecision, RunnerError, SystemCodexbarRunner, route_with_runner,
};
use serde_json::{Value, json};

use crate::herdr::support::{TempDir, write_executable};

const CODEX_USAGE_OK: &str =
    include_str!("../../../../tests/fixtures/codexbar/codex_usage_ok.json");
const ANTIGRAVITY_USAGE_OK: &str =
    include_str!("../../../../tests/fixtures/codexbar/antigravity_usage_ok.json");
const CURSOR_USAGE_OK: &str =
    include_str!("../../../../tests/fixtures/codexbar/cursor_usage_ok.json");
const CODEX_USAGE_ERROR: &str =
    include_str!("../../../../tests/fixtures/codexbar/codex_usage_error.json");
const CODEX_GUARD_OK: &str =
    include_str!("../../../../tests/fixtures/codexbar/codex_guard_ok.json");
const CODEX_GUARD_UNAVAILABLE: &str =
    include_str!("../../../../tests/fixtures/codexbar/codex_guard_unavailable.json");
const ANTIGRAVITY_GUARD_OK: &str =
    include_str!("../../../../tests/fixtures/codexbar/antigravity_guard_ok.json");
const CURSOR_GUARD_SESSION_OK: &str =
    include_str!("../../../../tests/fixtures/codexbar/cursor_guard_session_ok.json");
const CURSOR_GUARD_WEEKLY_OK: &str =
    include_str!("../../../../tests/fixtures/codexbar/cursor_guard_weekly_ok.json");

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
        let usage = HashMap::from([
            (Provider::Codex, Ok(ok_output(CODEX_USAGE_OK))),
            (Provider::Antigravity, Ok(ok_output(ANTIGRAVITY_USAGE_OK))),
            (Provider::Cursor, Ok(ok_output(CURSOR_USAGE_OK))),
        ]);
        let guard = HashMap::from([
            (
                (Provider::Codex, GuardWindow::Weekly),
                Ok(ok_output(CODEX_GUARD_OK)),
            ),
            (
                (Provider::Antigravity, GuardWindow::Session),
                Ok(ok_output(ANTIGRAVITY_GUARD_OK)),
            ),
            (
                (Provider::Cursor, GuardWindow::Session),
                Ok(ok_output(CURSOR_GUARD_SESSION_OK)),
            ),
            (
                (Provider::Cursor, GuardWindow::Weekly),
                Ok(ok_output(CURSOR_GUARD_WEEKLY_OK)),
            ),
        ]);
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

fn assert_all_unavailable(decision: &RouteDecision) {
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.command, None);
    assert_eq!(decision.evaluations.len(), 3);
    for eval in &decision.evaluations {
        assert_eq!(eval.status, CandidateStatus::Unavailable);
    }
}

fn guard_json(
    provider: &str,
    window: &str,
    remaining: &Value,
    decision: &str,
    unavailable_reason: Option<&str>,
    exit_code: i32,
) -> String {
    json!({
        "provider": provider,
        "window": window,
        "minimumRemainingPercent": 10,
        "remainingPercent": remaining,
        "decision": decision,
        "unavailableReason": unavailable_reason,
        "exitCode": exit_code
    })
    .to_string()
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
    for (value, id, title, minutes) in [
        (
            gemini_5h,
            "antigravity-quota-summary-gemini-5h",
            "Gemini 5-hour",
            300,
        ),
        (
            gemini_weekly,
            "antigravity-quota-summary-gemini-weekly",
            "Gemini weekly",
            10080,
        ),
    ] {
        if let Some(used) = value {
            extras.push(json!({
                "id": id,
                "title": title,
                "window": { "usedPercent": used, "windowMinutes": minutes }
            }));
        }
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
    for (key, value) in [
        ("primary", total),
        ("secondary", cursor),
        ("tertiary", third_party),
    ] {
        match value {
            Some(v) => {
                usage.insert(key.to_owned(), json!({ "usedPercent": v }));
            }
            None => {
                usage.remove(key);
            }
        }
    }
    Ok(serde_json::to_string(&parsed)?)
}

mod selection;

#[test]
fn system_runner_bounds_wait_and_kills_unresponsive_codexbar() -> Result<(), Box<dyn Error>> {
    let temp = TempDir::new("runner-timeout")?;
    let bin = write_executable(temp.path(), "codexbar", "#!/bin/sh\nexec sleep 30\n")?;
    let runner = SystemCodexbarRunner::with_program(bin).with_timeout(Duration::from_millis(150));

    let started = Instant::now();
    let decision = route_with_runner(&runner);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "timeout bound exceeded: {:?}",
        started.elapsed()
    );
    assert_all_unavailable(&decision);
    for eval in &decision.evaluations {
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
