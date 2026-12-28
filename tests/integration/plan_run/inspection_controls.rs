use super::*;

fn status(h: &Harness, at: &str) -> Result<Value, Box<dyn Error>> {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--at", at, "--state-dir"])
        .arg(&h.root)
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn inspection_applies_live_controls_and_delivery_history() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    agent_supervisor_runtime::control::set_paused(h.store.paths(), true)?;
    let paused = status(&h, "2026-12-15T14:01:00Z")?;
    assert_eq!(
        paused.pointer("/plan/items/0/reason"),
        Some(&json!("PAUSED"))
    );
    agent_supervisor_runtime::control::set_paused(h.store.paths(), false)?;
    h.pass(2, &source, &dispatcher)?;
    let reserved = status(&h, "2026-12-15T14:14:00Z")?;
    assert_eq!(
        reserved.pointer("/plan/items/0/reason"),
        Some(&json!("HANDLED"))
    );
    assert_eq!(reserved.pointer("/capacity/active/used"), Some(&json!(0)));
    assert_eq!(reserved.pointer("/capacity/open/used"), Some(&json!(0)));
    assert_eq!(reserved.pointer("/capacity/wakeups/used"), Some(&json!(1)));
    assert!(reserved.get("reservations").is_none());
    assert_eq!(
        reserved.get("source_observed_at"),
        Some(&json!("2026-12-15T14:02:00Z"))
    );
    let state = h.store.load_state()?.ok_or("state")?;
    agent_supervisor_runtime::control::ignore(
        &h.store,
        state.decisions().first().ok_or("decision")?.id(),
    )?;
    assert_eq!(
        status(&h, "2026-12-15T14:14:00Z")?.pointer("/plan/items/0/reason"),
        Some(&json!("IGNORED"))
    );
    Ok(())
}

struct Offline;
impl HerdrSource for Offline {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Err(HerdrError::EmptySnapshot)
    }
}

#[test]
fn stale_observations_are_degraded_and_invalid_inspection_is_read_only()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    h.pass(
        0,
        &Source::new(),
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
    )?;
    let result = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &Offline,
        &[&Source::new()],
        &Quota,
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
        &h.policies,
    );
    assert!(result.is_err());
    assert_eq!(
        status(&h, "2026-12-15T14:03:00Z")?.pointer("/plan/items/0/reason"),
        Some(&json!("DEGRADED"))
    );
    let before = fs::read(h.store.paths().database_file())?;
    for (command, at) in [("status", "invalid"), ("explain", "invalid")] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([command, "--json", "--at", at, "--state-dir"])
            .arg(&h.root)
            .env_clear()
            .output()?;
        assert!(!output.status.success());
        assert_eq!(fs::read(h.store.paths().database_file())?, before);
    }
    let corrupt_dir = h.root.join("corrupt-db");
    fs::create_dir_all(&corrupt_dir)?;
    fs::write(corrupt_dir.join("state.sqlite3"), b"invalid-sqlite")?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(&corrupt_dir)
        .env_clear()
        .output()?;
    assert!(!output.status.success());
    assert_eq!(
        fs::read(corrupt_dir.join("state.sqlite3"))?,
        b"invalid-sqlite"
    );
    assert_eq!(fs::read(h.store.paths().database_file())?, before);
    Ok(())
}

#[test]
fn observe_queue_visibly_disables_all_mutating_keys() -> Result<(), Box<dyn Error>> {
    let mut h = Harness::new()?;
    for rule in h.policies.planning.repositories.values_mut() {
        rule.policy = RepositoryPolicy::Observe;
    }
    h.pass(
        0,
        &Source::new(),
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
    )?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "top",
            "--snapshot",
            "--view",
            "queue",
            "--at",
            "2026-12-15T14:01:00Z",
            "--state-dir",
        ])
        .arg(&h.root)
        .env_clear()
        .output()?;
    assert!(output.status.success());
    let frame = String::from_utf8(output.stdout)?;
    assert!(frame.contains("DISABLED: observe"), "{frame}");
    assert!(frame.contains("Enter join"));
    assert!(frame.contains("? explain"));
    Ok(())
}

#[test]
fn one_off_pass_launches_only_the_selected_work_and_never_falls_back() -> Result<(), Box<dyn Error>>
{
    let mut h = Harness::new()?;
    let source = Source::new();
    {
        let mut body = source.body.borrow_mut();
        let issues = body
            .pointer_mut("/data/r0/issues/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("issues")?;
        let mut second = issues.first().ok_or("first issue")?.clone();
        second
            .as_object_mut()
            .ok_or("issue object")?
            .insert("id".into(), json!("acme-issue-2"));
        second
            .as_object_mut()
            .ok_or("issue object")?
            .insert("number".into(), json!(2));
        issues.push(second);
    }
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(
        0,
        &source,
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
    )?;
    h.policies.planning.only_work = Some("acme-corp/service#2".into());
    let report = h.pass(2, &source, &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 1);
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .decisions()
            .iter()
            .filter(
                |decision| decision.status() == agent_supervisor_store::store::DecisionStatus::Sent
            )
            .count(),
        1
    );
    assert_eq!(report.sent_decisions.len(), 1);
    h.policies.planning.only_work = Some("acme-corp/service#999".into());
    let report = h.pass(14, &source, &dispatcher)?;
    assert!(report.sent_decisions.is_empty());
    assert_eq!(dispatcher.calls.get(), 1);
    Ok(())
}
