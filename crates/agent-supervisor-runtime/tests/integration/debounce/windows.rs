use super::*;

#[test]
fn default_policy_allows_nights_and_weekends_without_moving_rate_limits()
-> Result<(), Box<dyn Error>> {
    let policy = WakeupPolicy::default();
    for raw in [
        "2026-12-18T22:00:00Z",
        "2026-12-19T12:00:00Z",
        "2026-12-20T01:00:00Z",
    ] {
        let at = ts(raw)?;
        assert!(
            matches!(
                evaluate_wakeup_gate(&at, &[], &policy)?,
                WakeupGate::Allow { .. }
            ),
            "{raw}"
        );
        assert!(is_within_weekday_window(&at, &policy)?);
    }
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-18T23:59:00Z",
        &[ts("2026-12-18T23:55:00Z")?],
        &policy,
        WakeupBlockReason::Debounce,
        "2026-12-19T00:05:00Z",
    )
}

#[test]
fn weekday_window_08_to_18_blocks_evenings_and_weekends_while_preserving_and_reevaluating_pending()
-> Result<(), Box<dyn Error>> {
    assert_weekday_window(RunMode::Live)
}

#[test]
fn dry_run_weekday_window_preserves_and_reevaluates_pending() -> Result<(), Box<dyn Error>> {
    assert_weekday_window(RunMode::DryRun)
}

fn assert_weekday_window(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let h = RunHarness::with_mode("weekday-window", "2026-12-18T17:58:00Z", mode)?;
    let policy = WakeupPolicy::default().with_weekday_hours(8, 18)?;
    let poll =
        |ci_runs, comments| h.poll_custom(ci_runs, comments, &h.codexbar, &h.dispatcher, &policy);
    let t_base = h.clock.now()?;
    let _ = poll(
        vec![ci_run(
            "ci-w",
            "ci",
            1,
            CiStatus::InProgress,
            None,
            Some(t_base),
        )?],
        Vec::new(),
    )?;

    let t_fri_in = h.clock.advance(Duration::from_secs(119))?;
    assert_eq!(t_fri_in, ts("2026-12-18T17:59:59Z")?);
    let c_fri_in = comment("c-fri-in", "alice", &t_fri_in)?;
    let pass_fri_in = poll(Vec::new(), vec![c_fri_in.clone()])?;
    assert_eq!(pass_fri_in.counters.wakeups, 1);
    h.record_handled(&pass_fri_in.sent_decisions, &t_fri_in)?;

    let t_fri_1800 = h.clock.advance(Duration::from_secs(1))?;
    let c_fri_after = comment("c-fri-1800", "bob", &t_fri_1800)?;
    let pass_fri_1800 = poll(Vec::new(), vec![c_fri_in.clone(), c_fri_after.clone()])?;
    assert_eq!(pass_fri_1800.counters.wakeups, 0);
    assert_eq!(
        pass_fri_1800.wakeup_deferral,
        Some(WakeupDeferral {
            reason: WakeupBlockReason::OutsideWindow,
            next_allowed_at: ts("2026-12-21T08:00:00Z")?,
            wakeups_in_last_hour: 1,
            hourly_cap: 4,
            last_wakeup_at: Some(t_fri_in),
        })
    );

    h.clock.set(ts("2026-12-19T12:00:00Z")?)?;
    let ci_sat_fail = ci_done("ci-w", 1, CiConclusion::Failure, &h.clock.now()?)?;
    let pass_sat = poll(
        vec![ci_sat_fail.clone()],
        vec![c_fri_in.clone(), c_fri_after.clone()],
    )?;
    assert_eq!(pass_sat.counters.wakeups, 0);
    assert_eq!(pass_sat.pending_decisions.len(), 2);

    h.clock.set(ts("2026-12-20T15:00:00Z")?)?;
    let ci_sun_ok = ci_done("ci-w", 2, CiConclusion::Success, &h.clock.now()?)?;
    let pass_sun = poll(
        vec![ci_sat_fail.clone(), ci_sun_ok.clone()],
        vec![c_fri_in.clone(), c_fri_after.clone()],
    )?;
    assert_eq!(pass_sun.counters.decisions_obsoleted, 1);
    assert_eq!(pass_sun.counters.wakeups, 0);

    h.clock.set(ts("2026-12-21T07:59:59Z")?)?;
    let pass_mon_early = poll(
        vec![ci_sat_fail.clone(), ci_sun_ok.clone()],
        vec![c_fri_in.clone(), c_fri_after.clone()],
    )?;
    assert_eq!(pass_mon_early.counters.wakeups, 0);

    let t_mon_open = h.clock.advance(Duration::from_secs(1))?;
    assert_eq!(t_mon_open, ts("2026-12-21T08:00:00Z")?);
    let pass_mon_open = poll(vec![ci_sat_fail, ci_sun_ok], vec![c_fri_in, c_fri_after])?;
    assert_eq!(pass_mon_open.counters.wakeups, 1);
    assert_eq!(pass_mon_open.sent_decisions.len(), 2);

    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 2 } else { 0 }
    );
    let state = h.store.load_state()?.ok_or("expected persisted state")?;
    let monday_kinds: Vec<&str> = state
        .decisions()
        .iter()
        .filter(|d| pass_mon_open.sent_decisions.contains(d.id()))
        .map(|d| d.kind().as_str())
        .collect();
    assert!(monday_kinds.contains(&KIND_PR_COMMENT));
    assert!(monday_kinds.contains(&KIND_CI_PASSED));
    assert!(!monday_kinds.contains(&KIND_DECLARED_BLOCKED));
    assert!(!monday_kinds.contains(&KIND_CI_FAILURE));
    Ok(())
}
