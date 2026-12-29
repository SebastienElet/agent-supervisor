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

    for (pct, expect_allow) in [
        (0.0, true),
        (42.5, true),
        (84.99, true),
        (84.999_999, true),
        (85.0, false),
        (85.000_001, false),
        (90.0, false),
        (100.0, false),
        (105.0, false),
    ] {
        let payload = cursor_fixture_with_grok_bot(&json!(pct))?;
        let runner = StubCodexbar::with_cursor_only(Ok(ok_output(payload)));
        let probe = read_grok_bot_usage(&runner);
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        if expect_allow {
            assert!(
                matches!(
                    gate,
                    BudgetGate::Allow {
                        grok_bot_used_percent: Some(used),
                        grok_bot_limit_percent: Some(limit),
                        ..
                    } if (used - pct).abs() < 1e-9 && (limit - 85.0).abs() < 1e-9
                ),
                "expected Allow at {pct}%, got {gate:?}"
            );
        } else {
            assert!(
                matches!(
                    gate,
                    BudgetGate::Block(ref d)
                        if d.reason == BudgetBlockReason::GrokBotUsageExceeded
                            && d.grok_bot_used_percent
                                .is_some_and(|v| (v - pct).abs() < 1e-9)
                            && d.next_budget_reset_at.is_none()
                ),
                "expected GrokBotUsageExceeded at {pct}%, got {gate:?}"
            );
        }
    }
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
