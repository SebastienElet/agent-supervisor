use super::*;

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
