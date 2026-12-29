use agent_supervisor_planning::budget::{BudgetGate, BudgetPolicy, evaluate_budget_gate};

use super::{TestResult, available_probe, ts};

#[test]
fn daily_and_weekly_counts_are_reporting_only_with_calendar_resets() -> TestResult {
    let policy = BudgetPolicy::default();
    let probe_ok = available_probe(40.0);

    let monday_four = vec![
        ts("2026-12-14T08:00:00Z")?,
        ts("2026-12-14T09:00:00Z")?,
        ts("2026-12-14T10:00:00Z")?,
        ts("2026-12-14T11:00:00Z")?,
    ];
    let allowed_mon = evaluate_budget_gate(
        &ts("2026-12-14T12:00:00Z")?,
        &monday_four,
        &probe_ok,
        &policy,
    )?;
    let BudgetGate::Allow { counters, .. } = allowed_mon else {
        return Err(format!("expected allowance at former daily cap, got {allowed_mon:?}").into());
    };
    assert_eq!(counters.wakeups_today, 4);
    assert_eq!(counters.daily_cap, 4);
    assert_eq!(counters.wakeups_this_week, 4);
    assert_eq!(counters.weekly_cap, 17);
    assert_eq!(counters.remaining_today, 0);
    assert_eq!(counters.remaining_this_week, 13);

    let tuesday_reset = ts("2026-12-15T00:00:00Z")?;
    let allowed_tue = evaluate_budget_gate(&tuesday_reset, &monday_four, &probe_ok, &policy)?;
    assert!(matches!(
        allowed_tue,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_today == 0
                && counters.wakeups_this_week == 4
                && counters.remaining_today == 4
    ));

    let mut sixteen_mon_thu = Vec::new();
    for day in [14_u8, 15, 16, 17] {
        for hour in [8_u8, 10, 12, 14] {
            sixteen_mon_thu.push(ts(&format!("2026-12-{day:02}T{hour:02}:00:00Z"))?);
        }
    }
    let fri_first = evaluate_budget_gate(
        &ts("2026-12-18T08:00:00Z")?,
        &sixteen_mon_thu,
        &probe_ok,
        &policy,
    )?;
    assert!(matches!(
        fri_first,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_this_week == 16
                && counters.remaining_this_week == 1
                && counters.remaining_today == 1
    ));

    let mut seventeen = sixteen_mon_thu;
    seventeen.push(ts("2026-12-18T08:00:00Z")?);
    let fri_second =
        evaluate_budget_gate(&ts("2026-12-18T09:00:00Z")?, &seventeen, &probe_ok, &policy)?;
    let BudgetGate::Allow { counters, .. } = fri_second else {
        return Err(format!("expected allowance at former weekly cap, got {fri_second:?}").into());
    };
    assert_eq!(counters.wakeups_this_week, 17);
    assert_eq!(counters.remaining_this_week, 0);
    assert_eq!(counters.remaining_today, 0);

    seventeen.push(ts("2026-12-18T09:00:00Z")?);
    assert!(matches!(
        evaluate_budget_gate(&ts("2026-12-18T10:00:00Z")?, &seventeen, &probe_ok, &policy)?,
        BudgetGate::Allow { counters, .. } if counters.wakeups_this_week == 18
    ));

    let next_monday = ts("2026-12-21T00:00:00Z")?;
    let allowed_next_week = evaluate_budget_gate(&next_monday, &seventeen, &probe_ok, &policy)?;
    assert!(matches!(
        allowed_next_week,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_this_week == 0 && counters.wakeups_today == 0
    ));

    for weekend in ["2026-12-19T12:00:00Z", "2026-12-20T12:00:00Z"] {
        let gate = evaluate_budget_gate(&ts(weekend)?, &[], &probe_ok, &policy)?;
        assert!(
            matches!(gate, BudgetGate::Allow { counters, .. } if counters.remaining_today == 4),
            "{weekend}"
        );
    }

    let zero_policy = BudgetPolicy::default().with_weekly_morning_reports_cost_percent(2.0)?;
    let zero_gate =
        evaluate_budget_gate(&ts("2026-12-14T10:00:00Z")?, &[], &probe_ok, &zero_policy)?;
    assert!(matches!(zero_gate, BudgetGate::Allow { .. }));
    let weekend = evaluate_budget_gate(&ts("2026-12-19T12:00:00Z")?, &[], &probe_ok, &zero_policy)?;
    assert!(matches!(weekend, BudgetGate::Allow { counters, .. } if counters.remaining_today == 0));
    Ok(())
}
