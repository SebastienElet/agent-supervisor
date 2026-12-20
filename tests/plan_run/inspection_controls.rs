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
fn inspection_applies_live_controls_and_current_reservations() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    agent_supervisor::control::set_paused(h.store.paths(), true)?;
    let paused = status(&h, "2026-12-15T14:01:00Z")?;
    assert_eq!(
        paused.pointer("/plan/items/0/reason"),
        Some(&json!("PAUSED"))
    );
    agent_supervisor::control::set_paused(h.store.paths(), false)?;
    h.pass(2, &source, &dispatcher)?;
    let reserved = status(&h, "2026-12-15T14:14:00Z")?;
    assert_eq!(
        reserved.pointer("/plan/items/0/reason"),
        Some(&json!("RESERVED"))
    );
    assert_eq!(reserved.pointer("/capacity/active/used"), Some(&json!(1)));
    assert_eq!(reserved.pointer("/capacity/open/used"), Some(&json!(1)));
    assert_eq!(reserved.pointer("/capacity/wakeups/used"), Some(&json!(1)));
    assert_eq!(
        reserved
            .get("reservations")
            .and_then(Value::as_object)
            .ok_or("reservations")?
            .len(),
        1
    );
    assert_eq!(
        reserved.get("source_observed_at"),
        Some(&json!("2026-12-15T14:02:00Z"))
    );
    let state = h.store.load_state()?.ok_or("state")?;
    agent_supervisor::control::ignore(&h.store, state.decisions().first().ok_or("decision")?.id())?;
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
        &agent_supervisor::run::DisabledWakeupDispatcher,
    )?;
    let result = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &Offline,
        &[&Source::new()],
        &Quota,
        &agent_supervisor::run::DisabledWakeupDispatcher,
        &h.policies,
    );
    assert!(result.is_err());
    assert_eq!(
        status(&h, "2026-12-15T14:03:00Z")?.pointer("/plan/items/0/reason"),
        Some(&json!("DEGRADED"))
    );
    let before = fs::read(h.store.paths().state_file())?;
    for (command, at) in [("status", "invalid"), ("explain", "invalid")] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([command, "--json", "--at", at, "--state-dir"])
            .arg(&h.root)
            .env_clear()
            .output()?;
        assert!(!output.status.success());
        assert_eq!(fs::read(h.store.paths().state_file())?, before);
    }
    fs::write(h.root.join("observations.json"), b"invalid")?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(&h.root)
        .env_clear()
        .output()?;
    assert!(!output.status.success());
    assert_eq!(fs::read(h.store.paths().state_file())?, before);
    Ok(())
}
