use agent_supervisor_planning::budget::{
    BudgetError, BudgetGate, BudgetPolicy, evaluate_budget_gate,
};
use agent_supervisor_planning::wakeup::{UtcOffset, WindowTimezone};

use super::{TestResult, available_probe, ts};

#[test]
fn timezone_dst_deduplication_and_clock_regression_are_enforced() -> TestResult {
    let paris = BudgetPolicy::default()
        .with_weekly_morning_reports_cost_percent(1.85)?
        .with_average_wakeup_cost_percent(0.04)?
        .with_timezone(WindowTimezone::EuropeParis);
    let probe_ok = available_probe(25.0);

    let monday_late = vec![ts("2026-12-14T22:30:00Z")?, ts("2026-12-14T22:30:00.000Z")?];
    let still_monday = evaluate_budget_gate(
        &ts("2026-12-14T22:59:59Z")?,
        &monday_late,
        &probe_ok,
        &paris,
    )?;
    let BudgetGate::Allow { counters, .. } = still_monday else {
        return Err(format!("expected Monday allowance in CET, got {still_monday:?}").into());
    };
    assert_eq!(counters.wakeups_today, 1);

    let tuesday_cet = evaluate_budget_gate(
        &ts("2026-12-14T23:00:00Z")?,
        &monday_late,
        &probe_ok,
        &paris,
    )?;
    assert!(matches!(
        tuesday_cet,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_today == 0 && counters.wakeups_this_week == 1
    ));

    let fri_before_spring_dst = vec![ts("2026-03-27T10:00:00Z")?];
    let spring_sunday = evaluate_budget_gate(
        &ts("2026-03-29T21:59:59Z")?,
        &fri_before_spring_dst,
        &probe_ok,
        &paris,
    )?;
    assert!(matches!(spring_sunday, BudgetGate::Allow { counters, .. }
        if counters.wakeups_this_week == 1));
    let spring_monday_gate = evaluate_budget_gate(
        &ts("2026-03-29T22:00:00Z")?,
        &fri_before_spring_dst,
        &probe_ok,
        &paris,
    )?;
    assert!(matches!(
        spring_monday_gate,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_this_week == 0 && counters.wakeups_today == 0
    ));

    let fri_before_autumn_dst = vec![ts("2026-10-23T10:00:00Z")?];
    let autumn_sunday = evaluate_budget_gate(
        &ts("2026-10-25T22:59:59Z")?,
        &fri_before_autumn_dst,
        &probe_ok,
        &paris,
    )?;
    assert!(matches!(autumn_sunday, BudgetGate::Allow { counters, .. }
        if counters.wakeups_this_week == 1));
    let autumn_monday_gate = evaluate_budget_gate(
        &ts("2026-10-25T23:00:00Z")?,
        &fri_before_autumn_dst,
        &probe_ok,
        &paris,
    )?;
    assert!(matches!(
        autumn_monday_gate,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_this_week == 0 && counters.wakeups_today == 0
    ));

    let fixed = BudgetPolicy::default()
        .with_timezone(WindowTimezone::Fixed(UtcOffset::from_minutes(-300)?));
    let reg = evaluate_budget_gate(
        &ts("2026-12-15T10:00:00Z")?,
        &[ts("2026-12-15T10:00:01Z")?],
        &probe_ok,
        &fixed,
    );
    assert!(matches!(reg, Err(BudgetError::ClockRegression { .. })));
    Ok(())
}
