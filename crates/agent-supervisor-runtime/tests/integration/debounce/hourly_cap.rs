use super::*;

#[test]
fn hourly_cap_of_4_blocks_fifth_wakeup_and_releases_grouped_pending_after_rolling_hour()
-> Result<(), Box<dyn Error>> {
    assert_hourly_cap(RunMode::Live)
}

#[test]
fn dry_run_hourly_cap_counts_persisted_simulations() -> Result<(), Box<dyn Error>> {
    assert_hourly_cap(RunMode::DryRun)
}

fn assert_hourly_cap(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let h = RunHarness::with_mode("hourly-cap-4", "2026-12-15T09:58:00Z", mode)?;
    let mut comments = Vec::new();
    let _ = h.poll_pr(Vec::new(), comments.clone())?;

    for step in 0..4_u32 {
        let delta = if step == 0 {
            Duration::from_mins(2)
        } else {
            Duration::from_mins(10)
        };
        let now = h.clock.advance(delta)?;
        comments.push(comment(&format!("c-cap-{step}"), "alice", &now)?);
        let report = h.poll_pr(Vec::new(), comments.clone())?;
        assert_eq!(report.counters.wakeups, 1);
        h.record_handled(&report.sent_decisions, &now)?;
    }

    let t_1040 = h.clock.advance(Duration::from_mins(10))?;
    assert_eq!(t_1040, ts("2026-12-15T10:40:00Z")?);
    comments.push(comment("c-cap-4", "alice", &t_1040)?);
    let pass_1040 = h.poll_pr(Vec::new(), comments.clone())?;
    assert_eq!(pass_1040.counters.events_detected, 1);
    assert_eq!(pass_1040.counters.wakeups, 0);
    assert_eq!(pass_1040.pending_decisions.len(), 1);
    assert_eq!(
        pass_1040.wakeup_deferral,
        Some(WakeupDeferral {
            reason: WakeupBlockReason::HourlyCap,
            next_allowed_at: ts("2026-12-15T11:00:00Z")?,
            wakeups_in_last_hour: 4,
            hourly_cap: 4,
            last_wakeup_at: Some(ts("2026-12-15T10:30:00Z")?),
        })
    );

    let t_1050 = h.clock.advance(Duration::from_mins(10))?;
    comments.push(comment("c-cap-5", "bob", &t_1050)?);
    let pass_1050 = h.poll_pr(Vec::new(), comments.clone())?;
    assert_eq!(pass_1050.counters.wakeups, 0);
    assert_eq!(pass_1050.pending_decisions.len(), 2);

    let t_1059 = h.clock.advance(Duration::from_secs(9 * 60 + 59))?;
    assert_eq!(t_1059, ts("2026-12-15T10:59:59Z")?);
    assert_eq!(h.poll_pr(Vec::new(), comments.clone())?.counters.wakeups, 0);

    let t_1100 = h.clock.advance(Duration::from_secs(1))?;
    assert_eq!(t_1100, ts("2026-12-15T11:00:00Z")?);
    let pass_1100 = h.poll_pr(Vec::new(), comments)?;
    assert_eq!(pass_1100.counters.wakeups, 1);
    assert_eq!(pass_1100.sent_decisions.len(), 2);
    assert!(pass_1100.pending_decisions.is_empty());
    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 5 } else { 0 }
    );
    Ok(())
}

#[test]
fn hourly_cap_is_independent_of_debounce_and_prevents_clock_hour_boundary_burst()
-> Result<(), Box<dyn Error>> {
    let zero_debounce_policy = WakeupPolicy::default().with_min_interval(Duration::ZERO)?;
    let burst_history = vec![
        ts("2026-12-15T10:00:00Z")?,
        ts("2026-12-15T10:01:00Z")?,
        ts("2026-12-15T10:02:00Z")?,
        ts("2026-12-15T10:03:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:04:00Z",
        &burst_history,
        &zero_debounce_policy,
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:00:00Z",
    )?;

    let high_cap_policy = WakeupPolicy::default().with_max_wakeups_per_hour(10)?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:09:59Z",
        &[ts("2026-12-15T10:00:00Z")?],
        &high_cap_policy,
        WakeupBlockReason::Debounce,
        "2026-12-15T10:10:00Z",
    )?;

    let cross_hour_history = vec![
        ts("2026-12-15T10:30:00Z")?,
        ts("2026-12-15T10:40:00Z")?,
        ts("2026-12-15T10:50:00Z")?,
        ts("2026-12-15T11:00:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T11:10:00Z",
        &cross_hour_history,
        &WakeupPolicy::default(),
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:30:00Z",
    )?;
    Ok(())
}
