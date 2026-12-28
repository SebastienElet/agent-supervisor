use std::{collections::HashMap, error::Error, process::Command, time::Duration};

use agent_supervisor_process::{
    command::{
        CommandOptions, CommandOutput, JsonCommandRunner, ProcessError, RunnerError, StreamPolicy,
        SystemJsonCommandRunner, TextCommandRunner, execute_command, execute_command_raw,
    },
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

#[test]
fn runner_error_display_is_program_agnostic() {
    let cases = [
        RunnerError::SpawnFailed("not found".to_owned()),
        RunnerError::TimedOut { timeout_ms: 500 },
        RunnerError::OutputTooLarge { limit_bytes: 1024 },
        RunnerError::InvalidUtf8,
        RunnerError::Io("broken pipe".to_owned()),
    ];
    for error in cases {
        let message = error.to_string();
        assert!(
            !message.to_ascii_lowercase().contains("codexbar"),
            "RunnerError::Display must not hardcode codexbar: `{message}`"
        );
    }
}

#[cfg(unix)]
#[test]
fn execute_command_raw_supports_stdin_env_stream_policies_and_bounds() -> TestResult {
    let mut echo = Command::new("/bin/sh");
    echo.args(["-c", "printf '%s:' \"$CUSTOM_FLAG\"; cat"])
        .env("CUSTOM_FLAG", "ok");
    let raw = execute_command_raw(
        &mut echo,
        Some(b"hello-stdin"),
        CommandOptions::new(Duration::from_secs(2)),
    )?;
    assert_eq!(raw.exit_code, Some(0));
    assert_eq!(raw.stdout, b"ok:hello-stdin");
    assert!(raw.stderr.is_empty());

    let mut exact = Command::new("/bin/sh");
    exact.args(["-c", "printf '12345'"]);
    let raw = execute_command_raw(
        &mut exact,
        None,
        CommandOptions::new(Duration::from_secs(2))
            .with_stdout(StreamPolicy::Reject { max_bytes: 5 }),
    )?;
    assert_eq!(raw.stdout, b"12345");

    let mut too_big = Command::new("/bin/sh");
    too_big.args(["-c", "printf '123456'"]);
    let overflow = execute_command_raw(
        &mut too_big,
        None,
        CommandOptions::new(Duration::from_secs(2))
            .with_stdout(StreamPolicy::Reject { max_bytes: 5 }),
    );
    assert!(matches!(
        overflow,
        Err(ProcessError::OutputTooLarge { limit_bytes: 5 })
    ));

    let mut truncated = Command::new("/bin/sh");
    truncated.args(["-c", "printf 'abcdefghij'; printf '1234567890' >&2"]);
    let raw = execute_command_raw(
        &mut truncated,
        None,
        CommandOptions::new(Duration::from_secs(2))
            .with_stdout(StreamPolicy::Truncate { max_bytes: 4 })
            .with_stderr(StreamPolicy::Truncate { max_bytes: 3 }),
    )?;
    assert_eq!(raw.stdout, b"abcd");
    assert_eq!(raw.stderr, b"123");

    let mut discarded = Command::new("/bin/sh");
    discarded.args(["-c", "printf 'out'; printf 'err' >&2"]);
    let raw = execute_command_raw(
        &mut discarded,
        None,
        CommandOptions::new(Duration::from_secs(2)).with_stderr(StreamPolicy::Discard),
    )?;
    assert_eq!(raw.stdout, b"out");
    assert!(raw.stderr.is_empty());

    let mut non_utf8 = Command::new("/bin/sh");
    non_utf8.args(["-c", "printf '\\377'"]);
    let raw = execute_command_raw(
        &mut non_utf8,
        None,
        CommandOptions::new(Duration::from_secs(2)),
    )?;
    assert_eq!(raw.stdout, vec![0xff]);
    let mut non_utf8_utf8 = Command::new("/bin/sh");
    non_utf8_utf8.args(["-c", "printf '\\377'"]);
    assert!(matches!(
        execute_command(&mut non_utf8_utf8, Duration::from_secs(2)),
        Err(RunnerError::InvalidUtf8)
    ));

    let mut missing = Command::new("/definitely/missing/binary-172");
    assert!(matches!(
        execute_command_raw(
            &mut missing,
            None,
            CommandOptions::new(Duration::from_secs(2)),
        ),
        Err(ProcessError::SpawnFailed(_))
    ));

    Ok(())
}

#[cfg(unix)]
#[test]
fn json_and_text_command_runners_separate_parsing_without_program_branching() -> TestResult {
    let runner = SystemJsonCommandRunner {
        timeout: Duration::from_secs(2),
    };
    let text = runner.run_text(
        "/bin/sh",
        &["-c".to_owned(), "printf '  plain-line\\n'".to_owned()],
    )?;
    assert_eq!(text, "plain-line");

    let json = runner.run(
        "/bin/sh",
        &["-c".to_owned(), "printf '{\"ok\":true}'".to_owned()],
    )?;
    assert_eq!(
        json.get("ok").and_then(serde_json::Value::as_bool),
        Some(true)
    );

    assert!(
        runner
            .run(
                "/bin/sh",
                &["-c".to_owned(), "printf 'plain-line'".to_owned()]
            )
            .is_err()
    );
    assert!(
        runner.run("git", &["--version".to_owned()],).is_err(),
        "JsonCommandRunner must not special-case git to bypass JSON parsing"
    );
    Ok(())
}
