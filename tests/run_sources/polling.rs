use super::*;

#[test]
fn linear_keeps_polling_while_bitbucket_waits_until_its_exact_interval()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_collect::bitbucket::{BitbucketConfig, BktCliTransport};
    use agent_supervisor_collect::linear::{LinearCliTransport, LinearConfig};
    use agent_supervisor_domain::Timestamp;
    use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
    use agent_supervisor_process::route::{
        CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
    };
    use agent_supervisor_runtime::run::{
        BitbucketAdapterSource, DisabledWakeupDispatcher, HerdrSource, LinearAdapterSource,
        RunPolicies, run_pass_with_sources,
    };
    struct Herdr;
    impl HerdrSource for Herdr {
        fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
            parse_snapshot_str(include_str!("../fixtures/herdr/snapshot_no_agents.json"))
        }
    }
    struct Codexbar;
    impl CodexbarRunner for Codexbar {
        fn run_usage(&self, _: Provider) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("unavailable".into()))
        }
        fn run_guard(&self, _: Provider, _: GuardWindow) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("unavailable".into()))
        }
    }
    let harness = Harness::new()?;
    let store = StateStore::new(harness.0.join("state"), RunMode::DryRun);
    let bitbucket = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(Vec::new(), true)?,
        BktCliTransport::with_binary(
            harness.0.join("bkt"),
            std::time::Duration::from_secs(5),
            None,
        ),
    );
    let linear = LinearAdapterSource::new(
        LinearConfig::new("ENG".into())?,
        LinearCliTransport::with_binary(
            harness.0.join("linear"),
            std::time::Duration::from_secs(5),
        ),
    );
    let collect = |at: &str| {
        run_pass_with_sources(
            &store,
            Timestamp::parse(at).map_err(agent_supervisor_runtime::run::RunError::Validation)?,
            &Herdr,
            &[&bitbucket, &linear],
            &Codexbar,
            &DisabledWakeupDispatcher,
            &RunPolicies::default(),
        )
    };
    let _ = collect("2026-12-15T14:00:00Z")?;
    let calls = fs::read_to_string(harness.0.join("calls"))?;
    let mut response: Value =
        serde_json::from_str(include_str!("../fixtures/linear/complete.json"))?;
    response.pointer_mut("/data/issues/nodes/0/comments/nodes").and_then(Value::as_array_mut).ok_or("comments")?.push(json!({"id":"new-comment","user":{"id":"reviewer"},"createdAt":"2026-12-15T14:01:00Z","updatedAt":"2026-12-15T14:01:00Z"}));
    harness.linear_response(&response)?;
    assert_eq!(collect("2026-12-15T14:01:59Z")?.counters.events_detected, 0);
    let linear_changed = collect("2026-12-15T14:02:00Z")?;
    assert_eq!(linear_changed.counters.events_detected, 1);
    assert!(
        linear_changed
            .new_events
            .iter()
            .all(|event| event.to_string().starts_with("linear:"))
    );
    assert_eq!(collect("2026-12-15T14:09:59Z")?.counters.events_detected, 0);
    assert_eq!(fs::read_to_string(harness.0.join("calls"))?, calls);
    let state = store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .adapter_memory(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?
            .collected_at
            .as_str(),
        "2026-12-15T14:00:00Z"
    );
    assert_eq!(collect("2026-12-15T14:10:00Z")?.counters.events_detected, 0);
    assert_eq!(
        fs::read_to_string(harness.0.join("calls"))?.lines().count(),
        30
    );
    Ok(())
}

#[test]
fn tick_dry_run_collects_without_creating_state_or_dispatch_configuration()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let state = h.0.join("preview-state");
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .env_clear()
        .args(["tick", "--dry-run", "--json", "--state-dir"])
        .arg(&state)
        .args(["--linear-team", "ACME"])
        .env("HOME", &h.0)
        .env("PATH", format!("{}:/usr/bin:/bin", h.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: RunReport = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report.plan.as_ref().ok_or("plan")?.items.len(), 1);
    assert_eq!(report.counters.wakeups, 0);
    assert!(report.preview);
    assert!(!state.exists());
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .env_clear()
        .args(["tick", "--json", "--state-dir"])
        .arg(&state)
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("--dry-run is required"));
    assert!(!state.exists());
    Ok(())
}
