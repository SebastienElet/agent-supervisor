use super::*;

#[test]
fn legacy_handled_records_preserve_status_and_pass_observations() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_store::store::MachineState;
    use serde_json::{Value, json};

    for (name, record, handled, acknowledged) in [
        ("extra", json!({"decision_id":"legacy", "handled_at":"2026-12-15T14:00:00Z", "outcome":"done", "reason":"complete", "action":"review", "note":"done", "pr":42}).to_string(), true, true),
        ("missing-time", json!({"decision_id":"legacy", "outcome":"done"}).to_string(), true, false),
        ("invalid-time", json!({"decision_id":"legacy", "handled_at":"invalid"}).to_string(), true, false),
        ("invalid-json", "{".to_owned(), true, false),
        ("wrong-id", json!({"decision_id":"other", "handled_at":"2026-12-15T14:00:00Z"}).to_string(), false, false),
    ] {
        let tmp = TempDir::new(name)?;
        let store = StateStore::new(tmp.path(), RunMode::Live);
        store.ensure_layout()?;
        let now = ts("2026-12-15T14:00:00Z")?;
        let id = DecisionId::parse("legacy")?;
        let mut state = MachineState::empty(RunMode::Live, now.clone());
        state.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(), DecisionKind::parse("pr_comment")?,
            vec![serde_json::from_value(json!("github:acme-corp/service#42:comment=comment-1"))?],
            NonEmptyText::parse("Review comment")?, now.clone(),
        )?)?;
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else { return Err("test lock busy".into()) };
        lock.save_state(&state)?;
        lock.release()?;
        fs::write(store.paths().handled_path(&id), &record)?;
        let before = fs::read(store.paths().state_file())?;
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["status", "--json", "--at", "2026-12-15T14:01:00Z", "--state-dir"])
            .arg(tmp.path()).env_clear().output()?;
        assert!(output.status.success(), "{name}: {}", String::from_utf8_lossy(&output.stderr));
        let status: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(status.pointer("/counters/decisions/handled"), Some(&json!(u8::from(handled))), "{name}");
        let log = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["top", "--snapshot", "--view", "log", "--at", "2026-12-15T14:01:00Z", "--state-dir"])
            .arg(tmp.path()).env_clear().output()?;
        assert!(log.status.success(), "{name}: {}", String::from_utf8_lossy(&log.stderr));
        assert_eq!(String::from_utf8(log.stdout)?.contains("acknowledged legacy"), acknowledged, "{name}");
        agent_supervisor_runtime::control::set_paused(store.paths(), true)?;
        for minute in [1, 2] {
            let report = run_pass(
                &store, ts(&format!("2026-12-15T14:0{minute}:00Z"))?,
                &StaticHerdr::failing("must not collect"),
                &StubAdapter::failing(AdapterId::Github, "must not collect"),
                &StubCodexbar::all_unavailable(),
                &RecordingDispatcher::failing("must not dispatch"),
            )?;
            assert_eq!(report.status, RunStatus::Paused);
            let observations: Value = serde_json::from_slice(&fs::read(tmp.path().join("observations.json"))?)?;
            let passes = observations.get("passes").and_then(Value::as_array).ok_or("passes")?;
            assert_eq!(passes.len(), minute);
            assert_eq!(passes.last().and_then(|pass| pass.get("at")), Some(&json!(format!("2026-12-15T14:0{minute}:00Z"))));
        }
        assert_eq!(fs::read(store.paths().state_file())?, before);
        assert_eq!(fs::read_to_string(store.paths().handled_path(&id))?, record);
    }
    Ok(())
}

#[test]
fn observation_persistence_warning_includes_the_underlying_error() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("observation-warning")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    agent_supervisor_runtime::control::set_paused(store.paths(), true)?;
    fs::write(tmp.path().join("observations.json"), b"{")?;
    let config = tmp.path().join("config.toml");
    fs::write(&config, b"version = 1\n")?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--repo",
            "acme-corp/service",
            "--observation-only",
            "--json",
            "--config",
        ])
        .arg(&config)
        .arg("--state-dir")
        .arg(tmp.path())
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = serde_json::from_slice::<serde_json::Value>(b"{")
        .err()
        .ok_or("expected JSON error")?;
    assert!(String::from_utf8(output.stderr)?.contains(&format!(
        "run: could not persist inspection observations: {expected}"
    )));
    Ok(())
}
