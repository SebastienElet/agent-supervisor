use super::*;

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

    let temp = TempRoot::new("budget", "system-codexbar-probe")?;
    let payload_file = temp.join("cursor_low.json");
    fs::write(&payload_file, cursor_fixture_with_grok_bot(&json!(42.0))?)?;

    let ok_bin = temp.join("codexbar-ok");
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

    let nonzero_bin = temp.join("codexbar-exit69");
    write_executable(
        &nonzero_bin,
        &format!("#!/bin/sh\ncat '{}'\nexit 69\n", payload_file.display()),
    )?;
    assert!(matches!(
        read_grok_bot_usage(&SystemCodexbarRunner::with_program(&nonzero_bin)),
        GrokBotUsageProbe::Unknown { .. }
    ));

    let slow_bin = temp.join("codexbar-slow");
    write_executable(&slow_bin, "#!/bin/sh\nexec sleep 30\n")?;
    assert!(matches!(
        read_grok_bot_usage(
            &SystemCodexbarRunner::with_program(&slow_bin).with_timeout(Duration::from_millis(120)),
        ),
        GrokBotUsageProbe::Unknown { .. }
    ));
    Ok(())
}
