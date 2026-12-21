use super::*;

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
    for invalid_grok_limit in [0.0, -1.0, 85.01, 90.0, f64::NAN, f64::INFINITY] {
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
        let BudgetGate::Block(def) = gate else {
            return Err(format!("expected weekend block at {weekend}").into());
        };
        assert_eq!(def.reason, BudgetBlockReason::NonWorkingDay);
        assert_eq!(def.next_budget_reset_at, Some(ts("2026-12-21T00:00:00Z")?));
    }

    let zero_policy = BudgetPolicy::default().with_weekly_morning_reports_cost_percent(2.0)?;
    let zero_gate =
        evaluate_budget_gate(&ts("2026-12-14T10:00:00Z")?, &[], &probe_ok, &zero_policy)?;
    assert!(matches!(zero_gate, BudgetGate::Allow { .. }));
    let weekend = evaluate_budget_gate(&ts("2026-12-19T12:00:00Z")?, &[], &probe_ok, &zero_policy)?;
    assert!(matches!(weekend, BudgetGate::Block(def)
        if def.reason == BudgetBlockReason::NonWorkingDay
            && def.next_budget_reset_at == Some(ts("2026-12-21T00:00:00Z")?)
    ));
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
    let blocked_spring = evaluate_budget_gate(
        &ts("2026-03-28T11:00:00Z")?,
        &fri_before_spring_dst,
        &probe_ok,
        &paris,
    )?;
    let BudgetGate::Block(def_spring) = blocked_spring else {
        return Err(format!("expected weekend block before DST, got {blocked_spring:?}").into());
    };
    assert_eq!(
        def_spring.next_budget_reset_at,
        Some(ts("2026-03-29T22:00:00Z")?)
    );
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
    let blocked_autumn = evaluate_budget_gate(
        &ts("2026-10-24T11:00:00Z")?,
        &fri_before_autumn_dst,
        &probe_ok,
        &paris,
    )?;
    let BudgetGate::Block(def_autumn) = blocked_autumn else {
        return Err(
            format!("expected weekend block before autumn DST, got {blocked_autumn:?}").into(),
        );
    };
    assert_eq!(
        def_autumn.next_budget_reset_at,
        Some(ts("2026-10-25T23:00:00Z")?)
    );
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

#[test]
fn grok_bot_85_percent_threshold_blocks_at_and_above_85_and_allows_strictly_below()
-> Result<(), Box<dyn Error>> {
    let policy = BudgetPolicy::default();
    let now = ts("2026-12-15T10:00:00Z")?;

    let fixture_runner = StubCodexbar::with_cursor_only(Ok(ok_output(CURSOR_USAGE_OK)));
    let fixture_probe = read_grok_bot_usage(&fixture_runner);
    let GrokBotUsageProbe::Available(reading) = &fixture_probe else {
        return Err(format!("expected Available from real fixture, got {fixture_probe:?}").into());
    };
    assert!((reading.used_percent - 85.094_314).abs() < 1e-6);
    assert_eq!(reading.window_minutes, Some(10_080));

    let fixture_gate = evaluate_budget_gate(&now, &[], &fixture_probe, &policy)?;
    let BudgetGate::Block(def) = fixture_gate else {
        return Err(format!("expected block on 85.094314%, got {fixture_gate:?}").into());
    };
    assert_eq!(def.reason, BudgetBlockReason::GrokBotUsageExceeded);
    assert_eq!(def.grok_bot_used_percent, Some(reading.used_percent));
    assert_approx(
        def.grok_bot_limit_percent,
        MAX_GROK_BOT_USAGE_PERCENT_EXCLUSIVE,
    );
    assert_eq!(def.next_budget_reset_at, None);

    for allowed_pct in [0.0, 42.5, 84.99, 84.999_999] {
        let payload = cursor_fixture_with_grok_bot(&json!(allowed_pct))?;
        let runner = StubCodexbar::with_cursor_only(Ok(ok_output(payload)));
        let probe = read_grok_bot_usage(&runner);
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(
            matches!(gate, BudgetGate::Allow { grok_bot_used_percent, .. } if (grok_bot_used_percent - allowed_pct).abs() < 1e-9),
            "expected Allow at {allowed_pct}%, got {gate:?}"
        );
    }

    for blocked_pct in [85.0, 85.000_001, 90.0, 100.0, 105.0] {
        let payload = cursor_fixture_with_grok_bot(&json!(blocked_pct))?;
        let runner = StubCodexbar::with_cursor_only(Ok(ok_output(payload)));
        let probe = read_grok_bot_usage(&runner);
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(
            matches!(
                gate,
                BudgetGate::Block(ref d)
                    if d.reason == BudgetBlockReason::GrokBotUsageExceeded
                        && d.grok_bot_used_percent
                            .is_some_and(|v| (v - blocked_pct).abs() < 1e-9)
                        && d.next_budget_reset_at.is_none()
            ),
            "expected GrokBotUsageExceeded at {blocked_pct}%, got {gate:?}"
        );
    }
    Ok(())
}

#[test]
fn runner_errors_nonzero_exits_and_process_failures_yield_unknown_usage_and_block()
-> Result<(), Box<dyn Error>> {
    let policy = BudgetPolicy::default();
    let now = ts("2026-12-15T10:00:00Z")?;
    let valid_low_payload = cursor_fixture_with_grok_bot(&json!(10.0))?;

    let runner_failures: Vec<Result<CommandOutput, RunnerError>> = vec![
        Err(RunnerError::SpawnFailed("codexbar not found".to_owned())),
        Err(RunnerError::TimedOut { timeout_ms: 30_000 }),
        Err(RunnerError::OutputTooLarge {
            limit_bytes: 2 * 1024 * 1024,
        }),
        Err(RunnerError::InvalidUtf8),
        Err(RunnerError::Io("broken pipe".to_owned())),
        Ok(CommandOutput {
            exit_code: Some(1),
            stdout: valid_low_payload.clone(),
            stderr: "error".to_owned(),
        }),
        Ok(CommandOutput {
            exit_code: Some(69),
            stdout: valid_low_payload.clone(),
            stderr: "unavailable".to_owned(),
        }),
        Ok(CommandOutput {
            exit_code: None,
            stdout: valid_low_payload,
            stderr: String::new(),
        }),
    ];

    for result in runner_failures {
        let runner = StubCodexbar::with_cursor_only(result);
        let probe = read_grok_bot_usage(&runner);
        assert!(matches!(probe, GrokBotUsageProbe::Unknown { .. }));
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(matches!(
            gate,
            BudgetGate::Block(ref d)
                if d.reason == BudgetBlockReason::GrokBotUsageUnknown
                    && d.grok_bot_used_percent.is_none()
                    && d.next_budget_reset_at.is_none()
        ));
    }

    let temp = TempDir::new("system-codexbar-probe")?;
    let payload_file = temp.path().join("cursor_low.json");
    fs::write(&payload_file, cursor_fixture_with_grok_bot(&json!(42.0))?)?;

    let ok_bin = temp.path().join("codexbar-ok");
    write_executable(
        &ok_bin,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ] && [ \"$3\" = \"cursor\" ]; then cat '{}'; exit 0; fi\nexit 1\n",
            payload_file.display()
        ),
    )?;
    let sys_ok = read_grok_bot_usage(&SystemCodexbarRunner::with_program(&ok_bin));
    assert!(matches!(
        sys_ok,
        GrokBotUsageProbe::Available(ref r) if (r.used_percent - 42.0).abs() < 1e-9
    ));

    let nonzero_bin = temp.path().join("codexbar-exit69");
    write_executable(
        &nonzero_bin,
        &format!("#!/bin/sh\ncat '{}'\nexit 69\n", payload_file.display()),
    )?;
    assert!(matches!(
        read_grok_bot_usage(&SystemCodexbarRunner::with_program(&nonzero_bin)),
        GrokBotUsageProbe::Unknown { .. }
    ));

    let slow_bin = temp.path().join("codexbar-slow");
    write_executable(&slow_bin, "#!/bin/sh\nexec sleep 30\n")?;
    assert!(matches!(
        read_grok_bot_usage(
            &SystemCodexbarRunner::with_program(&slow_bin).with_timeout(Duration::from_millis(120)),
        ),
        GrokBotUsageProbe::Unknown { .. }
    ));
    Ok(())
}
