use super::*;

#[test]
fn unrouted_skipped_and_failed_dispatches_do_not_consume_debounce_or_cap()
-> Result<(), Box<dyn Error>> {
    let h = RunHarness::new("non-consuming-passes", "2026-12-15T10:00:00Z")?;
    let policy = WakeupPolicy::default();
    let _ = h.poll_pr(Vec::new(), Vec::new())?;

    let t1 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let c1 = comment("c-1", "alice", &t1)?;
    let unrouted = h.poll_custom(
        Vec::new(),
        vec![c1.clone()],
        &StubCodexbar::all_unavailable(),
        &RecordingDispatcher::accepting(),
        &policy,
    )?;
    assert_eq!(unrouted.counters.wakeups, 0);
    assert!(unrouted.wakeup_deferral.is_none());

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let skipped = h.poll_custom(
        Vec::new(),
        vec![c1.clone()],
        &h.codexbar,
        &RecordingDispatcher::skipping(),
        &policy,
    )?;
    assert_eq!(skipped.counters.wakeups, 0);

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let failed = h.poll_custom(
        Vec::new(),
        vec![c1.clone()],
        &h.codexbar,
        &RecordingDispatcher::failing_webhook(503),
        &policy,
    );
    assert!(failed.is_err());

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let sent = h.poll_pr(Vec::new(), vec![c1])?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(sent.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn wakeup_history_persists_across_handled_requeue_and_suppresses_obsolete_wakeups()
-> Result<(), Box<dyn Error>> {
    let h = RunHarness::new("history-lifecycle", "2026-12-15T10:00:00Z")?;
    let policy = WakeupPolicy::default();
    let _ = h.poll_pr(Vec::new(), Vec::new())?;

    let t1 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let c1 = comment("c-1", "alice", &t1)?;
    let c2 = comment("c-2", "bob", &t1)?;
    let sent = h.poll_pr(Vec::new(), vec![c1.clone(), c2.clone()])?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(sent.sent_decisions.len(), 2);

    {
        let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
            return Err("expected lock".into());
        };
        let mut state = lock.load_state()?.ok_or("expected state")?;
        let d1 = sent.sent_decisions.first().ok_or("missing d1")?.clone();
        let d2 = sent.sent_decisions.get(1).ok_or("missing d2")?.clone();
        let claim = NonZeroU64::new(1).ok_or("non-zero")?;
        state.mark_decision_handled(&d1, t1.clone(), Some(claim), None)?;
        state.requeue_decision_pending(
            &d2,
            ts("2026-12-15T10:32:00Z")?,
            NonEmptyText::parse("Lease expired without action")?,
        )?;
        lock.save_state(&state)?;
        lock.release()?;
    }

    let state = h.store.load_state()?.ok_or("expected state")?;
    assert_eq!(extract_wakeup_timestamps(&state)?, vec![t1.clone()]);
    assert!(matches!(
        evaluate_state_wakeup_gate(&state, &ts("2026-12-15T10:11:59Z")?, &policy)?,
        WakeupGate::Defer(WakeupDeferral {
            reason: WakeupBlockReason::Debounce,
            wakeups_in_last_hour: 1,
            ..
        })
    ));

    h.clock.set(ts("2026-12-15T10:40:00Z")?)?;
    let t_resend = h.clock.now()?;
    let resend = h.poll_pr(Vec::new(), vec![c1.clone(), c2])?;
    assert_eq!(resend.counters.wakeups, 1);
    assert_eq!(resend.sent_decisions.len(), 1);
    let after_resend = h.store.load_state()?.ok_or("expected state")?;
    assert_eq!(
        extract_wakeup_timestamps(&after_resend)?,
        vec![t1, t_resend]
    );

    let t_fail_ci = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_bad = ci_done("ci-obs", 1, CiConclusion::Failure, &t_fail_ci)?;
    let deferred_bad = h.poll_pr(vec![ci_bad], vec![c1.clone()])?;
    assert_eq!(deferred_bad.counters.wakeups, 0);
    assert_eq!(deferred_bad.pending_decisions.len(), 1);

    let _ = h.clock.advance(Duration::from_mins(10))?;
    let cleared = h.poll_pr(Vec::new(), vec![c1])?;
    assert_eq!(cleared.counters.decisions_obsoleted, 1);
    assert_eq!(cleared.counters.wakeups, 0);
    assert!(cleared.pending_decisions.is_empty());
    assert!(cleared.wakeup_deferral.is_none());
    assert_eq!(h.dispatcher.batches().len(), 2);
    Ok(())
}
