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
            &t_base,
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
    let ci_sat_fail = ci_run(
        "ci-w",
        "ci",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        &h.clock.now()?,
    )?;
    let pass_sat = poll(
        vec![ci_sat_fail.clone()],
        vec![c_fri_in.clone(), c_fri_after.clone()],
    )?;
    assert_eq!(pass_sat.counters.wakeups, 0);
    assert_eq!(pass_sat.pending_decisions.len(), 2);

    h.clock.set(ts("2026-12-20T15:00:00Z")?)?;
    let ci_sun_ok = ci_run(
        "ci-w",
        "ci",
        2,
        CiStatus::Completed,
        Some(CiConclusion::Success),
        &h.clock.now()?,
    )?;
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
    assert_eq!(pass_mon_open.sent_decisions.len(), 3);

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
    assert_eq!(
        monday_kinds
            .iter()
            .filter(|kind| **kind == KIND_DECLARED_BLOCKED)
            .count(),
        1
    );
    assert!(!monday_kinds.contains(&KIND_CI_FAILURE));
    Ok(())
}

#[test]
fn weekday_window_calendar_bounds_handle_leap_years_and_all_days() -> Result<(), Box<dyn Error>> {
    let policy = WakeupPolicy::default().with_weekday_hours(8, 18)?;
    for (stamp, expected) in [
        ("2024-02-29T07:59:59Z", false),
        ("2024-02-29T08:00:00Z", true),
        ("2024-02-29T17:59:59.999999999Z", true),
        ("2024-02-29T18:00:00Z", false),
        ("2000-01-01T12:00:00Z", false),
        ("2026-01-01T08:00:00Z", true),
        ("2026-12-14T08:00:00Z", true),
        ("2026-12-19T08:00:00Z", false),
        ("2026-12-20T12:00:00Z", false),
    ] {
        assert_eq!(
            is_within_weekday_window(&ts(stamp)?, &policy)?,
            expected,
            "unexpected window result for {stamp}"
        );
    }
    Ok(())
}

#[test]
fn timezone_fixed_offset_and_europe_paris_dst_compute_exact_window_and_next_allowed()
-> Result<(), Box<dyn Error>> {
    let policy = WakeupPolicy::default().with_weekday_hours(8, 18)?;
    let paris = policy.with_timezone(WindowTimezone::EuropeParis);
    assert!(!is_within_weekday_window(
        &ts("2026-12-15T06:59:59Z")?,
        &paris
    )?);
    assert!(is_within_weekday_window(
        &ts("2026-12-15T07:00:00Z")?,
        &paris
    )?);
    assert!(is_within_weekday_window(
        &ts("2026-12-15T16:59:59Z")?,
        &paris
    )?);
    assert!(!is_within_weekday_window(
        &ts("2026-12-15T17:00:00Z")?,
        &paris
    )?);

    assert!(!is_within_weekday_window(
        &ts("2026-07-15T05:59:59Z")?,
        &paris
    )?);
    assert!(is_within_weekday_window(
        &ts("2026-07-15T06:00:00Z")?,
        &paris
    )?);
    assert!(is_within_weekday_window(
        &ts("2026-07-15T15:59:59Z")?,
        &paris
    )?);
    assert!(!is_within_weekday_window(
        &ts("2026-07-15T16:00:00Z")?,
        &paris
    )?);

    assert_deferral_unlocks_at_next_allowed(
        "2026-03-27T17:00:00Z",
        &[],
        &paris,
        WakeupBlockReason::OutsideWindow,
        "2026-03-30T06:00:00Z",
    )?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-03-29T00:30:00Z",
        &[],
        &paris,
        WakeupBlockReason::OutsideWindow,
        "2026-03-30T06:00:00Z",
    )?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-10-23T16:00:00Z",
        &[],
        &paris,
        WakeupBlockReason::OutsideWindow,
        "2026-10-26T07:00:00Z",
    )?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-10-25T00:30:00Z",
        &[],
        &paris,
        WakeupBlockReason::OutsideWindow,
        "2026-10-26T07:00:00Z",
    )?;

    let nyc_fixed = policy.with_timezone(WindowTimezone::Fixed(UtcOffset::from_minutes(-300)?));
    assert!(!is_within_weekday_window(
        &ts("2026-12-21T01:00:00Z")?,
        &nyc_fixed
    )?);
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-21T01:00:00Z",
        &[],
        &nyc_fixed,
        WakeupBlockReason::OutsideWindow,
        "2026-12-21T13:00:00Z",
    )?;
    Ok(())
}

#[test]
fn combined_guards_and_window_rollover_compute_exact_next_allowed_at() -> Result<(), Box<dyn Error>>
{
    let policy = WakeupPolicy::default().with_weekday_hours(8, 18)?;

    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T17:58:00Z",
        &[ts("2026-12-15T17:55:00Z")?],
        &policy,
        WakeupBlockReason::Debounce,
        "2026-12-16T08:00:00Z",
    )?;

    let four_morning = vec![
        ts("2026-12-15T10:00:00Z")?,
        ts("2026-12-15T10:10:00Z")?,
        ts("2026-12-15T10:20:00Z")?,
        ts("2026-12-15T10:30:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:35:00Z",
        &four_morning,
        &policy,
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:00:00Z",
    )?;

    let four_late_friday = vec![
        ts("2026-12-18T17:10:00Z")?,
        ts("2026-12-18T17:20:00Z")?,
        ts("2026-12-18T17:30:00Z")?,
        ts("2026-12-18T17:40:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-18T17:50:00Z",
        &four_late_friday,
        &policy,
        WakeupBlockReason::HourlyCap,
        "2026-12-21T08:00:00Z",
    )?;

    let stricter_cap = policy.with_max_wakeups_per_hour(2)?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:40:00Z",
        &four_morning,
        &stricter_cap,
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:20:00Z",
    )?;
    Ok(())
}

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
        &RecordingDispatcher::failing("HTTP 503"),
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
    let ci_bad = ci_run(
        "ci-obs",
        "ci",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        &t_fail_ci,
    )?;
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

#[test]
fn invalid_policy_and_future_wakeup_timestamps_fail_closed() -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        UtcOffset::from_minutes(-841),
        Err(agent_supervisor_planning::PlanningError::InvalidConfig { .. })
    ));
    assert!(matches!(
        UtcOffset::from_minutes(841),
        Err(agent_supervisor_planning::PlanningError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_max_wakeups_per_hour(0),
        Err(agent_supervisor_planning::PlanningError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_hourly_window(Duration::ZERO),
        Err(agent_supervisor_planning::PlanningError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_weekday_hours(18, 18),
        Err(agent_supervisor_planning::PlanningError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_weekday_hours(18, 8),
        Err(agent_supervisor_planning::PlanningError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_weekday_hours(8, 25),
        Err(agent_supervisor_planning::PlanningError::InvalidConfig { .. })
    ));

    let future_history = vec![ts("2026-12-15T14:05:00Z")?];
    assert!(matches!(
        evaluate_wakeup_gate(
            &ts("2026-12-15T14:00:00Z")?,
            &future_history,
            &WakeupPolicy::default(),
        ),
        Err(RunError::ClockRegression { .. })
    ));
    Ok(())
}
