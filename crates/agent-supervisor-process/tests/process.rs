use std::{collections::HashMap, error::Error, process::Command, time::Duration};

use agent_supervisor_process::{
    command::{CommandOutput, RunnerError, execute_command},
    herdr::{HerdrError, parse_snapshot_str},
    route::{Agent, CandidateStatus, CodexbarRunner, GuardWindow, Provider, route_with_runner},
    usage::{GrokBotUsageProbe, parse_grok_bot_usage, read_grok_bot_usage},
};

type TestResult = Result<(), Box<dyn Error>>;

struct StaticRunner {
    usage: HashMap<Provider, Result<CommandOutput, RunnerError>>,
    guard: HashMap<(Provider, GuardWindow), Result<CommandOutput, RunnerError>>,
}

impl CodexbarRunner for StaticRunner {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        self.usage
            .get(&provider)
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("unavailable".to_owned())))
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        self.guard
            .get(&(provider, window))
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("unavailable".to_owned())))
    }
}

#[test]
fn herdr_parser_validates_topology_and_rejects_malformed_envelopes() -> TestResult {
    assert!(matches!(
        parse_snapshot_str(""),
        Err(HerdrError::EmptySnapshot)
    ));
    assert!(matches!(
        parse_snapshot_str(
            r#"{"id":"cli:api:snapshot","error":{"code":"server_unavailable","message":"down"}}"#
        ),
        Err(HerdrError::ApiError { ref code, .. }) if code == "server_unavailable"
    ));
    let snapshot = parse_snapshot_str(
        r#"{
            "id": "cli:api:snapshot",
            "result": {
                "type": "session_snapshot",
                "snapshot": {
                    "version": "0.9.5",
                    "protocol": 22,
                    "focused_workspace_id": "w1",
                    "focused_tab_id": "w1:t1",
                    "focused_pane_id": "w1:p1",
                    "workspaces": [{"workspace_id":"w1","active_tab_id":"w1:t1","tab_count":1,"pane_count":1,"agent_status":"idle"}],
                    "tabs": [{"tab_id":"w1:t1","workspace_id":"w1","pane_count":1,"agent_status":"idle"}],
                    "panes": [{"pane_id":"w1:p1","terminal_id":"term_1","workspace_id":"w1","tab_id":"w1:t1","agent_status":"idle"}],
                    "layouts": [],
                    "agents": []
                }
            }
        }"#,
    )?;
    assert_eq!(snapshot.counters().workspaces(), 1);
    assert!(snapshot.agents().is_empty());
    Ok(())
}

#[test]
fn route_respects_quota_guards_and_grok_bot_usage_fails_closed() {
    let mut usage = HashMap::new();
    usage.insert(
        Provider::Codex,
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: r#"[{"provider":"codex","usage":{"secondary":{"usedPercent":95.0}}}]"#
                .to_owned(),
            stderr: String::new(),
        }),
    );
    usage.insert(
        Provider::Antigravity,
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: r#"[{"provider":"antigravity","usage":{"extraRateWindows":[{"id":"antigravity-quota-summary-gemini-5h","window":{"usedPercent":10.0}},{"id":"antigravity-quota-summary-gemini-weekly","window":{"usedPercent":20.0}}]}}]"#.to_owned(),
            stderr: String::new(),
        }),
    );
    let mut guard = HashMap::new();
    guard.insert(
        (Provider::Antigravity, GuardWindow::Session),
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: r#"{"provider":"antigravity","window":"session","decision":"ok","remainingPercent":80.0}"#.to_owned(),
            stderr: String::new(),
        }),
    );
    let runner = StaticRunner { usage, guard };
    let decision = route_with_runner(&runner);
    assert_eq!(decision.agent, Agent::Agy);
    assert_eq!(decision.provider, Some(Provider::Antigravity));
    assert_eq!(
        decision.evaluations.first().map(|e| e.status),
        Some(CandidateStatus::QuotaExceeded)
    );

    assert!(parse_grok_bot_usage("not-json").is_err());
    assert!(matches!(
        read_grok_bot_usage(&runner),
        GrokBotUsageProbe::Unknown { .. }
    ));
}

#[cfg(unix)]
#[test]
fn execute_command_enforces_timeout() {
    let result = execute_command(
        Command::new("/bin/sleep").arg("10"),
        Duration::from_millis(100),
    );
    assert!(matches!(result, Err(RunnerError::TimedOut { .. })));
}
