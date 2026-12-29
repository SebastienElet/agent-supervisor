use agent_supervisor_planning::budget::{
    BudgetError, BudgetPolicy, PLAN_WAKEUP_COST_HIGH_PERCENT, PLAN_WAKEUP_COST_LOW_PERCENT,
    PLAN_WAKEUP_COST_NOMINAL_PERCENT, Percent, WEEKLY_BUDGET_LIMIT_PERCENT, WakeupCostAssumption,
};

use super::{TestResult, assert_approx};

#[test]
fn weekly_cap_formula_stays_strictly_under_two_percent_across_plan_assumptions_and_measured_costs()
-> TestResult {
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
