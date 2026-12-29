use super::*;

#[test]
fn operator_notifications_never_reserve_an_agent() -> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "observed-stall")?;
    let store = tmp.store(RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let pr = open_pr(18, 'a', clock.now()?.as_str())?.build()?;
    let work = format!("pr:{}", pr.key());
    let agent = make_agent(&AgentSpec {
        terminal_id: "term_review",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 10,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let herdr = StaticHerdr::from_snapshot(herdr_snapshot(vec![agent])?);
    let dispatcher = RecordingDispatcher::accepting();
    let pass = || -> Result<RunReport, Box<dyn Error>> {
        let now = clock.now()?;
        let adapter = StaticAdapter::ok(github_adapter(
            &now,
            vec![pr.clone()],
            Vec::new(),
            Vec::new(),
        )?);
        Ok(agent_supervisor_runtime::run::run_pass(
            &store,
            now,
            &herdr,
            &adapter,
            &StubCodexbar::codex_eligible(),
            &dispatcher,
        )?)
    };
    pass()?;
    clock.advance(DEFAULT_BLOCKED_THRESHOLD)?;
    let pending = pass()?.pending_decisions;
    let id = pending.first().ok_or("missing stall notification")?;
    let state = store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.find_decision(id).ok_or("decision")?.kind().as_str(),
        KIND_DECLARED_BLOCKED
    );
    clock.advance(Duration::from_mins(1))?;
    assert_eq!(pass()?.plan.ok_or("plan")?.capacity.active.used, 0);
    clock.advance(Duration::from_mins(1))?;
    assert_eq!(pass()?.plan.ok_or("plan")?.capacity.active.used, 0);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected live lock".into());
    };
    let mut raw: serde_json::Value = serde_json::to_value(lock.load_state()?.ok_or("state")?)?;
    raw.pointer_mut("/planning")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("planning")?
        .insert(
            "reservations".to_owned(),
            json!({
                work.as_str(): {
                    "candidate_id": id.as_str(),
                    "work_id": work.as_str(),
                    "repository": pr.repository().as_str(),
                    "reserved_at": clock.now()?.as_str(),
                    "delivery": "Dispatched",
                    "active": true,
                }
            }),
        );
    fs::remove_file(store.paths().database_file())?;
    fs::write(store.paths().state_file(), serde_json::to_vec(&raw)?)?;
    lock.release()?;
    clock.advance(Duration::from_mins(1))?;
    assert_eq!(pass()?.plan.ok_or("plan")?.capacity.active.used, 0);
    let saved: serde_json::Value = serde_json::to_value(store.load_state()?.ok_or("state")?)?;
    assert!(saved.pointer("/planning/reservations").is_none());
    assert!(dispatcher.batches().is_empty());
    Ok(())
}
