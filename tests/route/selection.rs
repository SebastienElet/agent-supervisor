use super::*;

#[test]
fn selects_codex_first_when_all_recorded_quotas_are_under_90() -> Result<(), Box<dyn Error>> {
    let runner = FakeRunner::all_ok();
    let decision = route_with_runner(&runner);

    assert_eq!(decision.agent, Agent::Codex);
    assert_eq!(decision.provider, Some(Provider::Codex));
    assert_eq!(decision.command, Some(vec!["codex".to_owned()]));
    assert_eq!(decision.evaluations.len(), 1);
    assert_eq!(eval_at(&decision, 0)?.status, CandidateStatus::Eligible);
    assert_eq!(
        runner.recorded_calls()?,
        vec![
            Call::Usage(Provider::Codex),
            Call::Guard(Provider::Codex, GuardWindow::Weekly),
        ]
    );
    Ok(())
}

#[test]
fn falls_back_from_codex_to_agy_then_grok_and_finally_none() -> Result<(), Box<dyn Error>> {
    let mut runner = FakeRunner::all_ok();
    runner.set_usage(
        Provider::Codex,
        Ok(ok_output(set_codex_weekly(json!(90.0))?)),
    );

    let agy_decision = route_with_runner(&runner);
    assert_eq!(agy_decision.agent, Agent::Agy);
    assert_eq!(agy_decision.provider, Some(Provider::Antigravity));
    assert_eq!(
        agy_decision.command,
        Some(vec![
            "agy".to_owned(),
            "--model".to_owned(),
            "gemini-4-neon-high".to_owned(),
        ])
    );
    assert_eq!(agy_decision.evaluations.len(), 2);
    assert_eq!(
        eval_at(&agy_decision, 0)?.status,
        CandidateStatus::QuotaExceeded
    );
    assert_eq!(eval_at(&agy_decision, 1)?.status, CandidateStatus::Eligible);

    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(
            Some(json!(10.0)),
            Some(json!(90.0)),
        )?)),
    );
    let grok_decision = route_with_runner(&runner);
    assert_eq!(grok_decision.agent, Agent::Grok);
    assert_eq!(grok_decision.provider, Some(Provider::Cursor));
    assert_eq!(
        grok_decision.command,
        Some(vec![
            "cursor-agent".to_owned(),
            "--model".to_owned(),
            "grok-4.7".to_owned(),
        ])
    );
    assert_eq!(grok_decision.evaluations.len(), 3);
    assert_eq!(
        eval_at(&grok_decision, 2)?.status,
        CandidateStatus::Eligible
    );

    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(
            Some(json!(90.0)),
            Some(json!(5.0)),
        )?)),
    );
    assert_eq!(route_with_runner(&runner).agent, Agent::Grok);

    runner.set_usage(
        Provider::Cursor,
        Ok(ok_output(set_cursor_windows(
            Some(json!(10.0)),
            Some(json!(10.0)),
            Some(json!(90.0)),
        )?)),
    );
    let none_decision = route_with_runner(&runner);
    assert_eq!(none_decision.agent, Agent::None);
    assert_eq!(none_decision.provider, None);
    assert_eq!(none_decision.command, None);
    assert_eq!(none_decision.evaluations.len(), 3);
    assert_eq!(
        eval_at(&none_decision, 2)?.status,
        CandidateStatus::QuotaExceeded
    );
    Ok(())
}

#[test]
fn enforces_strict_under_90_percent_boundary_on_all_windows() -> Result<(), Box<dyn Error>> {
    let mut runner = FakeRunner::all_ok();
    runner.set_usage(
        Provider::Codex,
        Ok(ok_output(set_codex_weekly(json!(89.99))?)),
    );
    runner.set_guard(
        Provider::Codex,
        GuardWindow::Weekly,
        Ok(ok_output(
            json!({
                "provider": "codex",
                "window": "weekly",
                "minimumRemainingPercent": 10,
                "remainingPercent": 10.01,
                "decision": "ok",
                "unavailableReason": null,
                "exitCode": 0
            })
            .to_string(),
        )),
    );
    assert_eq!(route_with_runner(&runner).agent, Agent::Codex);

    runner.set_usage(
        Provider::Codex,
        Ok(ok_output(set_codex_weekly(json!(90.0))?)),
    );
    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(
            Some(json!(89.99)),
            Some(json!(89.99)),
        )?)),
    );
    runner.set_guard(
        Provider::Antigravity,
        GuardWindow::Session,
        Ok(ok_output(
            json!({
                "provider": "antigravity",
                "window": "session",
                "minimumRemainingPercent": 10,
                "remainingPercent": 10.01,
                "decision": "ok",
                "unavailableReason": null,
                "exitCode": 0
            })
            .to_string(),
        )),
    );
    assert_eq!(route_with_runner(&runner).agent, Agent::Agy);

    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(
            Some(json!(90.0)),
            Some(json!(10.0)),
        )?)),
    );
    for (total, cursor, third) in [
        (json!(90.0), json!(10.0), json!(10.0)),
        (json!(10.0), json!(90.0), json!(10.0)),
        (json!(10.0), json!(10.0), json!(90.0)),
    ] {
        runner.set_usage(
            Provider::Cursor,
            Ok(ok_output(set_cursor_windows(
                Some(total),
                Some(cursor),
                Some(third),
            )?)),
        );
        let decision = route_with_runner(&runner);
        assert_eq!(decision.agent, Agent::None);
        assert_eq!(decision.command, None);
    }
    Ok(())
}

#[test]
fn rejects_error_field_empty_json_invalid_types_and_missing_windows() -> Result<(), Box<dyn Error>>
{
    let mut runner = FakeRunner::all_ok();
    runner.set_usage(Provider::Codex, Ok(ok_output(CODEX_USAGE_ERROR)));
    runner.set_usage(
        Provider::Antigravity,
        Ok(ok_output(set_antigravity_windows(Some(json!(10.0)), None)?)),
    );
    runner.set_usage(
        Provider::Cursor,
        Ok(ok_output(set_cursor_windows(
            Some(json!(10.0)),
            Some(json!(10.0)),
            None,
        )?)),
    );

    let decision = route_with_runner(&runner);
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.command, None);
    assert_eq!(decision.evaluations.len(), 3);
    for eval in &decision.evaluations {
        assert_eq!(eval.status, CandidateStatus::Unavailable);
    }

    let mut dup_agy: Value = serde_json::from_str(ANTIGRAVITY_USAGE_OK)?;
    let extras = first_usage_mut(&mut dup_agy)?
        .get_mut("extraRateWindows")
        .and_then(Value::as_array_mut)
        .ok_or("extraRateWindows must be an array")?;
    extras.push(json!({
        "id": "antigravity-quota-summary-gemini-5h",
        "title": "Duplicate Gemini 5-hour",
        "window": { "usedPercent": 5.0, "windowMinutes": 300 }
    }));

    let bad_codex_payloads = [
        String::new(),
        "   \n".to_owned(),
        "{not json".to_owned(),
        "[]".to_owned(),
        "{}".to_owned(),
        json!([{"provider": "cursor", "usage": {"secondary": {"usedPercent": 10}}}]).to_string(),
        json!([{"provider": "codex", "error": null, "usage": {"secondary": {"usedPercent": 10}}}])
            .to_string(),
        set_codex_weekly(json!("14"))?,
        set_codex_weekly(json!(-1.0))?,
        set_codex_weekly(json!(null))?,
    ];
    for payload in bad_codex_payloads {
        let mut r = FakeRunner::all_ok();
        r.set_usage(Provider::Codex, Ok(ok_output(payload)));
        r.set_usage(Provider::Antigravity, Ok(ok_output(dup_agy.to_string())));
        r.set_usage(Provider::Cursor, Ok(ok_output("[]")));
        let d = route_with_runner(&r);
        assert_eq!(d.agent, Agent::None);
        assert_eq!(d.command, None);
        assert_eq!(eval_at(&d, 0)?.status, CandidateStatus::Unavailable);
        assert_eq!(eval_at(&d, 1)?.status, CandidateStatus::Unavailable);
        assert_eq!(eval_at(&d, 2)?.status, CandidateStatus::Unavailable);
    }
    Ok(())
}

#[test]
fn rejects_nonzero_exit_code_even_when_stdout_contains_valid_quota_json() {
    let mut runner = FakeRunner::all_ok();
    runner.set_usage(Provider::Codex, Ok(exit_output(1, CODEX_USAGE_OK)));
    runner.set_usage(
        Provider::Antigravity,
        Ok(exit_output(1, ANTIGRAVITY_USAGE_OK)),
    );
    runner.set_usage(Provider::Cursor, Ok(exit_output(69, CURSOR_USAGE_OK)));

    let decision = route_with_runner(&runner);
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.command, None);
    assert_eq!(decision.evaluations.len(), 3);
    for eval in &decision.evaluations {
        assert_eq!(eval.status, CandidateStatus::Unavailable);
        assert!(eval.guard.is_none());
    }
}

#[test]
fn guard_cross_check_rejects_exit_69_and_exit_1() -> Result<(), Box<dyn Error>> {
    let mut runner = FakeRunner::all_ok();
    runner.set_guard(
        Provider::Codex,
        GuardWindow::Weekly,
        Ok(exit_output(69, CODEX_GUARD_UNAVAILABLE)),
    );
    runner.set_guard(
        Provider::Antigravity,
        GuardWindow::Session,
        Ok(exit_output(
            1,
            json!({
                "provider": "antigravity",
                "window": "session",
                "minimumRemainingPercent": 10,
                "remainingPercent": 5.0,
                "decision": "block",
                "unavailableReason": null,
                "exitCode": 1
            })
            .to_string(),
        )),
    );
    runner.set_guard(
        Provider::Cursor,
        GuardWindow::Weekly,
        Ok(exit_output(
            69,
            json!({
                "provider": "cursor",
                "window": "weekly",
                "minimumRemainingPercent": 10,
                "remainingPercent": null,
                "decision": "unknown",
                "unavailableReason": "timeout",
                "exitCode": 69
            })
            .to_string(),
        )),
    );

    let decision = route_with_runner(&runner);
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.command, None);
    assert_eq!(eval_at(&decision, 0)?.status, CandidateStatus::Unavailable);
    assert_eq!(
        eval_at(&decision, 0)?.guard.as_ref().map(|g| g.status),
        Some(GuardStatus::Unavailable)
    );
    assert_eq!(
        eval_at(&decision, 1)?.status,
        CandidateStatus::QuotaExceeded
    );
    assert_eq!(
        eval_at(&decision, 1)?.guard.as_ref().map(|g| g.status),
        Some(GuardStatus::InsufficientQuota)
    );
    assert_eq!(eval_at(&decision, 2)?.status, CandidateStatus::Unavailable);
    assert_eq!(
        eval_at(&decision, 2)?.guard.as_ref().map(|g| g.status),
        Some(GuardStatus::Unavailable)
    );
    Ok(())
}

#[test]
fn guard_cross_check_rejects_boundary_remaining_and_non_ok_json() -> Result<(), Box<dyn Error>> {
    let mut boundary_runner = FakeRunner::all_ok();
    boundary_runner.set_guard(
        Provider::Codex,
        GuardWindow::Weekly,
        Ok(ok_output(
            json!({
                "provider": "codex",
                "window": "weekly",
                "minimumRemainingPercent": 10,
                "remainingPercent": 10.0,
                "decision": "ok",
                "unavailableReason": null,
                "exitCode": 0
            })
            .to_string(),
        )),
    );
    let boundary_decision = route_with_runner(&boundary_runner);
    assert_eq!(boundary_decision.agent, Agent::Agy);
    assert_eq!(
        eval_at(&boundary_decision, 0)?.status,
        CandidateStatus::QuotaExceeded
    );

    let mut bad_guard_runner = FakeRunner::all_ok();
    bad_guard_runner.set_guard(
        Provider::Codex,
        GuardWindow::Weekly,
        Ok(ok_output(
            json!({
                "provider": "codex",
                "window": "weekly",
                "minimumRemainingPercent": 10,
                "remainingPercent": 86,
                "decision": "unknown",
                "unavailableReason": "stale",
                "exitCode": 0
            })
            .to_string(),
        )),
    );
    let bad_guard_decision = route_with_runner(&bad_guard_runner);
    assert_eq!(bad_guard_decision.agent, Agent::Agy);
    assert_eq!(
        eval_at(&bad_guard_decision, 0)?.status,
        CandidateStatus::Unavailable
    );
    Ok(())
}
