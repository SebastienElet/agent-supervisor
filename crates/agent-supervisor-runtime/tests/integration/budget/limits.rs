use super::*;

#[test]
fn configured_grok_bot_threshold_blocks_at_and_above_limit_and_allows_strictly_below()
-> Result<(), Box<dyn Error>> {
    let policy = BudgetPolicy::default().with_max_grok_bot_usage_percent(85.0)?;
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
    assert_approx(def.grok_bot_limit_percent, 85.0);
    assert_eq!(def.next_budget_reset_at, None);

    for allowed_pct in [0.0, 42.5, 84.99, 84.999_999] {
        let payload = cursor_fixture_with_grok_bot(&json!(allowed_pct))?;
        let runner = StubCodexbar::with_cursor_only(Ok(ok_output(payload)));
        let probe = read_grok_bot_usage(&runner);
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(
            matches!(gate, BudgetGate::Allow { grok_bot_used_percent: Some(used), grok_bot_limit_percent: Some(limit), .. }
                if (used - allowed_pct).abs() < 1e-9 && (limit - 85.0).abs() < 1e-9),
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
    let configured = BudgetPolicy::default().with_max_grok_bot_usage_percent(95.0)?;
    let absent = BudgetPolicy::default();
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
        let gate = evaluate_budget_gate(&now, &[], &probe, &configured)?;
        assert!(matches!(
            gate,
            BudgetGate::Block(ref d)
                if d.reason == BudgetBlockReason::GrokBotUsageUnknown
                    && d.grok_bot_used_percent.is_none()
                    && (d.grok_bot_limit_percent - 95.0).abs() < 1e-9
                    && d.next_budget_reset_at.is_none()
        ));
        assert!(matches!(
            evaluate_budget_gate(&now, &[], &probe, &absent)?,
            BudgetGate::Allow {
                grok_bot_limit_percent: None,
                ..
            }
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

#[test]
fn absent_grok_bot_limit_allows_high_and_unknown_usage_and_configured_limit_accepts_above_85()
-> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-15T10:00:00Z")?;
    let default_policy = BudgetPolicy::default();
    assert_eq!(default_policy.max_grok_bot_usage_percent(), None);
    for valid_grok_limit in [0.01, 85.0, 85.01, 90.0, 95.0, 100.0] {
        let configured =
            BudgetPolicy::default().with_max_grok_bot_usage_percent(valid_grok_limit)?;
        assert_eq!(
            configured.max_grok_bot_usage_percent(),
            Some(valid_grok_limit)
        );
    }

    for probe in [
        available_probe(85.0),
        available_probe(94.7),
        available_probe(100.0),
        GrokBotUsageProbe::Unknown {
            reason: "cursor usage unavailable".to_owned(),
        },
    ] {
        let gate = evaluate_budget_gate(&now, &[], &probe, &default_policy)?;
        assert!(
            matches!(gate, BudgetGate::Allow { .. }),
            "expected absent Grok Bot limit to allow {probe:?}, got {gate:?}"
        );
    }

    let policy_95 = BudgetPolicy::default().with_max_grok_bot_usage_percent(95.0)?;
    assert!(matches!(
        evaluate_budget_gate(&now, &[], &available_probe(94.7), &policy_95)?,
        BudgetGate::Allow { .. }
    ));
    assert!(matches!(
        evaluate_budget_gate(&now, &[], &available_probe(95.0), &policy_95)?,
        BudgetGate::Block(ref d)
            if d.reason == BudgetBlockReason::GrokBotUsageExceeded
                && (d.grok_bot_limit_percent - 95.0).abs() < 1e-9
    ));

    let policy_100 = BudgetPolicy::default().with_max_grok_bot_usage_percent(100.0)?;
    assert!(matches!(
        evaluate_budget_gate(&now, &[], &available_probe(99.9), &policy_100)?,
        BudgetGate::Allow { .. }
    ));
    assert!(matches!(
        evaluate_budget_gate(&now, &[], &available_probe(100.0), &policy_100)?,
        BudgetGate::Block(ref d)
            if d.reason == BudgetBlockReason::GrokBotUsageExceeded
                && (d.grok_bot_limit_percent - 100.0).abs() < 1e-9
    ));
    Ok(())
}
