use super::*;

#[test]
fn debounce_delays_only_dispatch_while_2min_polling_detects_reevaluates_and_groups_pending()
-> Result<(), Box<dyn Error>> {
    assert_debounce_groups_reevaluated_pending(RunMode::Live)
}

#[test]
fn dry_run_debounce_uses_persisted_simulations_and_groups_reevaluated_pending()
-> Result<(), Box<dyn Error>> {
    assert_debounce_groups_reevaluated_pending(RunMode::DryRun)
}

fn assert_debounce_groups_reevaluated_pending(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let h = RunHarness::with_mode("debounce-1400-1410", "2026-12-15T13:58:00Z", mode)?;
    let t_base = h.clock.now()?;
    let _ = h.poll_pr(
        vec![ci_run(
            "ci-1",
            "ci",
            1,
            CiStatus::InProgress,
            None,
            Some(t_base),
        )?],
        Vec::new(),
    )?;

    let t_1400 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_v1_ok = ci_done("ci-1", 1, CiConclusion::Success, &t_1400)?;
    let pass_1400 = h.poll_pr(vec![ci_v1_ok.clone()], Vec::new())?;
    assert_eq!(pass_1400.counters.events_detected, 1);
    assert_eq!(pass_1400.counters.wakeups, 1);
    assert!(pass_1400.wakeup_deferral.is_none());

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let c_1401 = comment("c-1401", "reviewer", &ts("2026-12-15T14:01:00Z")?)?;
    let pass_1402 = h.poll_pr(vec![ci_v1_ok.clone()], vec![c_1401.clone()])?;
    assert_eq!(pass_1402.counters.events_detected, 1);
    assert_eq!(pass_1402.counters.decisions_created, 1);
    assert_eq!(pass_1402.counters.wakeups, 0);
    assert_eq!(pass_1402.pending_decisions.len(), 1);
    assert_eq!(
        pass_1402.wakeup_deferral,
        Some(WakeupDeferral {
            reason: WakeupBlockReason::Debounce,
            next_allowed_at: ts("2026-12-15T14:10:00Z")?,
            wakeups_in_last_hour: 1,
            hourly_cap: 4,
            last_wakeup_at: Some(t_1400.clone()),
        })
    );

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_v2_fail = ci_done(
        "ci-1",
        2,
        CiConclusion::Failure,
        &ts("2026-12-15T14:03:00Z")?,
    )?;
    let pass_1404 = h.poll_pr(
        vec![ci_v1_ok.clone(), ci_v2_fail.clone()],
        vec![c_1401.clone()],
    )?;
    assert_eq!(pass_1404.counters.events_detected, 1);
    assert_eq!(pass_1404.counters.wakeups, 0);
    assert_eq!(pass_1404.pending_decisions.len(), 2);

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_v3_ok = ci_done(
        "ci-1",
        3,
        CiConclusion::Success,
        &ts("2026-12-15T14:05:00Z")?,
    )?;
    let pass_1406 = h.poll_pr(
        vec![ci_v1_ok.clone(), ci_v2_fail.clone(), ci_v3_ok.clone()],
        vec![c_1401.clone()],
    )?;
    assert_eq!(pass_1406.counters.events_detected, 1);
    assert_eq!(pass_1406.counters.decisions_obsoleted, 1);
    assert_eq!(pass_1406.counters.decisions_created, 1);
    assert_eq!(pass_1406.counters.wakeups, 0);

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let pass_1408 = h.poll_pr(
        vec![ci_v1_ok.clone(), ci_v2_fail.clone(), ci_v3_ok.clone()],
        vec![c_1401.clone()],
    )?;
    assert_eq!(pass_1408.counters.wakeups, 0);
    assert_eq!(pass_1408.pending_decisions.len(), 2);

    let t_1410 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    assert_eq!(t_1410, ts("2026-12-15T14:10:00Z")?);
    let pass_1410 = h.poll_pr(vec![ci_v1_ok, ci_v2_fail, ci_v3_ok], vec![c_1401])?;
    assert_eq!(pass_1410.counters.wakeups, 1);
    assert_eq!(pass_1410.sent_decisions.len(), 2);
    assert!(pass_1410.pending_decisions.is_empty());

    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 2 } else { 0 }
    );
    let state = h.store.load_state()?.ok_or("expected persisted state")?;
    let second_kinds: Vec<&str> = state
        .decisions()
        .iter()
        .filter(|d| pass_1410.sent_decisions.contains(d.id()))
        .map(|d| d.kind().as_str())
        .collect();
    assert!(second_kinds.contains(&KIND_PR_COMMENT));
    assert!(second_kinds.contains(&KIND_CI_PASSED));
    assert!(!second_kinds.contains(&KIND_CI_FAILURE));

    assert_eq!(extract_wakeup_timestamps(&state)?, vec![t_1400, t_1410]);
    assert!(
        state
            .history()
            .iter()
            .any(|d| d.kind().as_str() == KIND_CI_FAILURE && d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn debounce_enforces_exact_10_minute_boundary_and_deduplicates_instant_formats()
-> Result<(), Box<dyn Error>> {
    let policy = WakeupPolicy::default();
    let history = vec![ts("2026-12-15T14:00:00.500Z")?];

    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T14:10:00.499999999Z",
        &history,
        &policy,
        WakeupBlockReason::Debounce,
        "2026-12-15T14:10:00.5Z",
    )?;

    let duplicate_instant_history = vec![
        ts("2026-12-15T10:00:00Z")?,
        ts("2026-12-15T10:00:00.0Z")?,
        ts("2026-12-15T10:00:00.000000000Z")?,
    ];
    let gate = evaluate_wakeup_gate(
        &ts("2026-12-15T10:10:00Z")?,
        &duplicate_instant_history,
        &policy,
    )?;
    assert_eq!(
        gate,
        WakeupGate::Allow {
            wakeups_in_last_hour: 1,
            hourly_cap: 4,
            last_wakeup_at: Some(ts("2026-12-15T10:00:00Z")?),
        }
    );
    Ok(())
}
