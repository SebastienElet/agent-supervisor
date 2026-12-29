use super::*;

#[test]
fn default_threshold_is_three_hours_and_config_is_adjustable_with_strict_validation()
-> Result<(), Box<dyn Error>> {
    assert_eq!(DEFAULT_BLOCKED_THRESHOLD_SECS, 10_800);
    assert_eq!(DEFAULT_BLOCKED_THRESHOLD, Duration::from_hours(3));
    assert_eq!(
        BlockedConfig::default().threshold(),
        DEFAULT_BLOCKED_THRESHOLD
    );
    assert!(matches!(
        BlockedConfig::new(Duration::ZERO),
        Err(RunError::InvalidConfig { .. })
    ));
    assert!(matches!(
        BlockedConfig::from_secs(0),
        Err(RunError::InvalidConfig { .. })
    ));

    let custom_config = BlockedConfig::from_secs(45 * 60)?;
    assert_eq!(custom_config.threshold(), Duration::from_mins(45));

    let tmp = TempRoot::new("blocked", "custom-threshold")?;
    let store = tmp.store(RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-31T23:30:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let pr = open_pr(11, 'a', "2026-12-31T23:30:00Z")?.build()?;

    let baseline = run_pr_pass(
        &store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        custom_config,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert_eq!(baseline.counters.decisions_created, 0);

    let before_threshold = clock.advance(Duration::from_secs(45 * 60 - 1))?;
    let p_before = run_pr_pass(
        &store,
        before_threshold,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        custom_config,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_before.counters.decisions_created, 0);
    assert_eq!(p_before.counters.decisions_needed, 0);

    let exact_year_rollover = clock.advance(Duration::from_secs(1))?;
    assert_eq!(exact_year_rollover.as_str(), "2027-01-01T00:15:00Z");
    let p_exact = run_pr_pass(
        &store,
        exact_year_rollover,
        &empty_herdr,
        vec![pr],
        Vec::new(),
        custom_config,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_exact.counters.decisions_created, 0);
    assert_eq!(p_exact.counters.decisions_needed, 0);
    let diagnostics = read_blocked_state(store.paths())?.ok_or("blocked state")?;
    assert!(
        diagnostics
            .works()
            .values()
            .any(|work| work.declared_decision_id.is_some())
    );

    Ok(())
}
