use std::error::Error;

use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::budget::{
    BudgetError, BudgetGate, BudgetPolicy, GrokBotUsageProbe, GrokBotUsageReading,
    PLAN_WAKEUP_COST_HIGH_PERCENT, PLAN_WAKEUP_COST_LOW_PERCENT, PLAN_WAKEUP_COST_NOMINAL_PERCENT,
    Percent, WEEKLY_BUDGET_LIMIT_PERCENT, WakeupCostAssumption, evaluate_budget_gate,
};
use agent_supervisor_planning::wakeup::{UtcOffset, WindowTimezone};

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

const fn available_probe(used_percent: f64) -> GrokBotUsageProbe {
    GrokBotUsageProbe::Available(GrokBotUsageReading {
        used_percent,
        window_minutes: Some(10_080),
        resets_at: None,
    })
}

fn assert_approx(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "expected {expected}, got {actual}"
    );
}

#[test]
fn weekly_cap_formula_stays_strictly_under_two_percent_across_plan_assumptions_and_measured_costs()
-> Result<(), Box<dyn Error>> {
    assert_approx(
        WakeupCostAssumption::Low.as_f64(),
        PLAN_WAKEUP_COST_LOW_PERCENT,
    );
    assert_approx(
        WakeupCostAssumption::Nominal.as_f64(),
        PLAN_WAKEUP_COST_NOMINAL_PERCENT,
    );
    assert_approx(
        WakeupCostAssumption::High.as_f64(),
        PLAN_WAKEUP_COST_HIGH_PERCENT,
    );

    let exact_cases = [
        (0.20, 0.04, 44_usize, 9_usize),
        (0.20, 0.06, 29_usize, 6_usize),
        (0.20, 0.09, 19_usize, 4_usize),
        (0.00, 0.04, 49_usize, 10_usize),
        (0.45, 0.04, 38_usize, 8_usize),
        (0.45, 0.06, 25_usize, 5_usize),
        (0.45, 0.09, 17_usize, 4_usize),
        (0.45, 0.073, 21_usize, 5_usize),
        (1.85, 0.04, 3_usize, 1_usize),
        (1.97, 0.04, 0_usize, 0_usize),
        (2.00, 0.04, 0_usize, 0_usize),
        (2.50, 0.04, 0_usize, 0_usize),
    ];

    for (reports_cost, wakeup_cost, expected_weekly, expected_daily) in exact_cases {
        let policy = BudgetPolicy::default()
            .with_weekly_morning_reports_cost_percent(reports_cost)?
            .with_average_wakeup_cost_percent(wakeup_cost)?;
        let caps = policy.compute_caps();
        assert_eq!(
            caps.weekly_cap, expected_weekly,
            "reports={reports_cost} wakeup={wakeup_cost}"
        );
        assert_eq!(
            caps.daily_cap, expected_daily,
            "reports={reports_cost} wakeup={wakeup_cost}"
        );
        if reports_cost < WEEKLY_BUDGET_LIMIT_PERCENT {
            assert!(
                caps.projected_weekly_max_percent < WEEKLY_BUDGET_LIMIT_PERCENT,
                "projected {} must stay strictly below 2% (reports={reports_cost}, wakeup={wakeup_cost})",
                caps.projected_weekly_max_percent
            );
            let with_one_more =
                caps.projected_weekly_max_percent + caps.average_wakeup_cost_percent;
            assert!(
                with_one_more >= WEEKLY_BUDGET_LIMIT_PERCENT - 1e-9,
                "weekly_cap={} is not tight: one more gives {with_one_more}",
                caps.weekly_cap
            );
        }
    }

    let daily_helper = BudgetPolicy::from_assumption(WakeupCostAssumption::Nominal)
        .with_daily_morning_report_cost_percent(0.04)?;
    assert_eq!(daily_helper.compute_caps().weekly_cap, 29);
    assert_eq!(daily_helper.compute_caps().daily_cap, 6);

    let four_day_week = BudgetPolicy::default()
        .with_working_days_per_week(4)?
        .with_daily_morning_report_cost_percent(0.05)?
        .with_wakeup_cost_assumption(WakeupCostAssumption::High);
    assert_eq!(four_day_week.compute_caps().weekly_cap, 19);
    assert_eq!(four_day_week.compute_caps().daily_cap, 5);

    for invalid_wakeup in [0.0, -0.01, f64::NAN, f64::INFINITY, 100.01, 0.000_000_1] {
        assert!(matches!(
            BudgetPolicy::default().with_average_wakeup_cost_percent(invalid_wakeup),
            Err(BudgetError::InvalidConfig { .. })
        ));
    }
    for invalid_reports in [-0.01, f64::NAN, f64::NEG_INFINITY, 100.01] {
        assert!(matches!(
            BudgetPolicy::default().with_weekly_morning_reports_cost_percent(invalid_reports),
            Err(BudgetError::InvalidConfig { .. })
        ));
    }
    for invalid_days in [0_usize, 6_usize] {
        assert!(matches!(
            BudgetPolicy::default().with_working_days_per_week(invalid_days),
            Err(BudgetError::InvalidConfig { .. })
        ));
    }
    for invalid_grok_limit in [
        0.0,
        -1.0,
        100.01,
        150.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        assert!(matches!(
            BudgetPolicy::default().with_max_grok_bot_usage_percent(invalid_grok_limit),
            Err(BudgetError::InvalidConfig { .. })
        ));
    }
    assert!(Percent::from_micro_percent(100_000_001).is_err());
    Ok(())
}

#[test]
fn daily_and_weekly_counts_are_reporting_only_with_calendar_resets() -> Result<(), Box<dyn Error>> {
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
            matches!(gate, BudgetGate::Allow { counters, .. }
            if counters.remaining_today == 4),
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

#[test]
fn timezone_dst_deduplication_and_clock_regression_are_enforced() -> Result<(), Box<dyn Error>> {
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
