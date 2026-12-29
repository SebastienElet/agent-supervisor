use super::*;

#[test]
fn declares_blocked_at_exact_three_hour_boundary_and_emits_only_once_while_unchanged()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "exact-3h-once")?;
    let store = tmp.store(RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let agent = make_agent(&AgentSpec {
        terminal_id: "term_0004",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 10,
        completion_seq: None,
        focused: true,
        revision: 1,
    })?;
    let herdr = StaticHerdr::from_snapshot(herdr_snapshot(vec![agent])?);
    let pr = open_pr(42, 'a', "2026-12-16T08:00:00Z")?.build()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let run_at = |at: Timestamp| -> Result<RunReport, Box<dyn Error>> {
        let adapter = StaticAdapter::ok(github_adapter(
            &at,
            vec![pr.clone()],
            Vec::new(),
            Vec::new(),
        )?);
        Ok(run_pass(
            &store,
            at,
            &herdr,
            &adapter,
            &codexbar,
            &dispatcher,
        )?)
    };

    let p0 = run_at(clock.now()?)?;
    assert_eq!(p0.status, RunStatus::BaselineInitialized);

    let p1 = run_at(clock.advance(Duration::from_secs(3 * 3600 - 1))?)?;
    assert_eq!(p1.counters.decisions_created, 0);
    assert_eq!(p1.counters.wakeups, 0);

    let p2 = run_at(clock.advance(Duration::from_secs(1))?)?;
    assert_eq!(p2.counters.decisions_created, 1);
    assert_eq!(p2.counters.decisions_needed, 1);
    assert_eq!(p2.counters.wakeups, 0);
    assert!(p2.sent_decisions.is_empty());
    assert_eq!(p2.pending_decisions.len(), 1);
    assert!(dispatcher.batches().is_empty());

    let p3 = run_at(clock.advance(Duration::from_hours(3))?)?;
    assert_eq!(p3.counters.decisions_created, 0);
    assert_eq!(p3.counters.decisions_needed, 1);
    assert_eq!(p3.counters.wakeups, 0);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected live lock".into());
    };
    let mut state = lock.load_state()?.ok_or("expected state")?;
    let dismissed_at = clock.advance(Duration::from_mins(1))?;
    for decision_id in &p2.pending_decisions {
        state.mark_decision_obsolete(
            decision_id,
            dismissed_at.clone(),
            NonEmptyText::parse("Operator dismissed the inactivity report")?,
        )?;
    }
    lock.save_state(&state)?;
    lock.release()?;

    let p4 = run_at(clock.advance(Duration::from_hours(4))?)?;
    assert_eq!(p4.counters.decisions_created, 0);
    assert_eq!(p4.counters.decisions_needed, 0);
    assert_eq!(p4.counters.wakeups, 0);

    let persisted = store.load_state()?.ok_or("expected state")?;
    assert_eq!(persisted.decisions().len(), 0);
    assert_eq!(persisted.history().len(), 1);
    assert!(
        persisted
            .history()
            .iter()
            .all(|d| d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}
