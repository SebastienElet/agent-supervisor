use super::*;

#[test]
fn default_schedule_dispatches_at_night_and_on_weekends_with_budget_checks()
-> Result<(), Box<dyn Error>> {
    for start in ["2026-12-18T21:58:00Z", "2026-12-19T11:58:00Z"] {
        let mut h = BudgetRunHarness::new("unrestricted", start, RunMode::Live)?;
        h.poll_low()?;
        let now = h.clock.advance(Duration::from_mins(2))?;
        h.comments.push(comment("new-comment", "alice", &now)?);
        let report = h.poll_low()?;
        assert_eq!(report.wakeup_deferral, None);
        assert_eq!(report.budget_deferral, None);
        assert_eq!(report.counters.wakeups, 1);
        assert_eq!(h.dispatcher.batches().len(), 1);
    }
    Ok(())
}

#[test]
fn malformed_missing_or_duplicate_grok_bot_payloads_yield_unknown_usage_and_block()
-> Result<(), Box<dyn Error>> {
    let policy = BudgetPolicy::default().with_max_grok_bot_usage_percent(85.0)?;
    let now = ts("2026-12-15T10:00:00Z")?;

    let mut missing_window: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    if let Some(extras) = missing_window
        .pointer_mut("/0/usage/extraRateWindows")
        .and_then(Value::as_array_mut)
    {
        extras.clear();
    }
    let mut duplicate_window: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    if let Some(extras) = duplicate_window
        .pointer_mut("/0/usage/extraRateWindows")
        .and_then(Value::as_array_mut)
    {
        extras.push(json!({
            "id": GROK_BOT_WINDOW_ID,
            "title": "Duplicate Grok Bot",
            "window": { "usedPercent": 10.0 }
        }));
    }

    let bad_payloads = vec![
        String::new(),
        "   \n\t ".to_owned(),
        "{not json".to_owned(),
        "[]".to_owned(),
        "{}".to_owned(),
        json!([{"provider": "codex", "usage": {"extraRateWindows": [{"id": GROK_BOT_WINDOW_ID, "window": {"usedPercent": 10.0}}]}}]).to_string(),
        json!([{"provider": "cursor", "error": null, "usage": {"extraRateWindows": [{"id": GROK_BOT_WINDOW_ID, "window": {"usedPercent": 10.0}}]}}]).to_string(),
        json!([{"provider": "cursor", "usage": {"error": "stale", "extraRateWindows": [{"id": GROK_BOT_WINDOW_ID, "window": {"usedPercent": 10.0}}]}}]).to_string(),
        json!([{"provider": "cursor", "usage": {}}]).to_string(),
        json!([{"provider": "cursor", "usage": {"extraRateWindows": ["not-an-object"]}}]).to_string(),
        json!([{"provider": "cursor", "usage": {"extraRateWindows": [{"id": GROK_BOT_WINDOW_ID}]}}]).to_string(),
        missing_window.to_string(),
        duplicate_window.to_string(),
        cursor_fixture_with_grok_bot(&json!("40"))?,
        cursor_fixture_with_grok_bot(&json!(null))?,
        cursor_fixture_with_grok_bot(&json!(-0.1))?,
        cursor_fixture_with_grok_bot(&json!(true))?,
    ];

    for payload in bad_payloads {
        assert!(
            parse_grok_bot_usage(&payload).is_err(),
            "expected parse failure for payload: {payload}"
        );
        let runner = StubCodexbar::with_cursor_only(Ok(ok_output(payload)));
        let probe = read_grok_bot_usage(&runner);
        assert!(matches!(probe, GrokBotUsageProbe::Unknown { .. }));
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(matches!(
            gate,
            BudgetGate::Block(ref d) if d.reason == BudgetBlockReason::GrokBotUsageUnknown
        ));
    }
    Ok(())
}

#[test]
fn run_pass_with_budget_blocks_unknown_or_high_usage_and_groups_pending_on_recovery()
-> Result<(), Box<dyn Error>> {
    assert_usage_guard_and_recovery(RunMode::Live)
}

#[test]
fn dry_run_blocks_unknown_or_high_usage_and_simulates_grouped_pending_on_recovery()
-> Result<(), Box<dyn Error>> {
    assert_usage_guard_and_recovery(RunMode::DryRun)
}

fn assert_usage_guard_and_recovery(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let mut h = BudgetRunHarness::new("run-usage-guard", "2026-12-14T08:00:00Z", mode)?;
    let high_usage = StubCodexbar::codex_eligible_with_cursor_usage(Ok(ok_output(CURSOR_USAGE_OK)));
    let unknown_usage = StubCodexbar::codex_eligible_with_cursor_usage(Err(
        RunnerError::SpawnFailed("cursor usage missing".to_owned()),
    ));

    let _ = h.poll_low()?;

    let t1 = h.clock.advance(Duration::from_mins(2))?;
    h.comments.push(comment("c-1", "alice", &t1)?);
    let p1 = h.poll_with(&unknown_usage, &h.dispatcher)?;
    assert_eq!(p1.counters.wakeups, 0);
    assert_eq!(p1.pending_decisions.len(), 1);
    assert!(h.dispatcher.batches().is_empty());
    assert_eq!(
        p1.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageUnknown)
    );
    let roundtrip_p1: RunReport = serde_json::from_str(&serde_json::to_string(&p1)?)?;
    assert_eq!(roundtrip_p1.budget_deferral, p1.budget_deferral);

    let t2 = h.clock.advance(Duration::from_mins(2))?;
    h.comments.push(comment("c-2", "bob", &t2)?);
    let p2 = h.poll_with(&high_usage, &h.dispatcher)?;
    assert_eq!(p2.counters.wakeups, 0);
    assert_eq!(p2.pending_decisions.len(), 2);
    assert!(h.dispatcher.batches().is_empty());
    assert_eq!(
        p2.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );

    if mode == RunMode::Live {
        let _ = h.clock.advance(Duration::from_mins(2))?;
        let failing = RecordingDispatcher::failing("HTTP 503");
        assert!(matches!(
            h.poll_with(&h.low_usage_codexbar, &failing),
            Err(RunError::WebhookRejected { status_code: 503 })
        ));

        let _ = h.clock.advance(Duration::from_mins(2))?;
        let skipping = RecordingDispatcher::skipping();
        let p4 = h.poll_with(&h.low_usage_codexbar, &skipping)?;
        assert_eq!(p4.counters.wakeups, 0);
        assert_eq!(p4.pending_decisions.len(), 2);
    }

    let _ = h.clock.advance(Duration::from_mins(2))?;
    let p5 = h.poll_low()?;
    assert_eq!(p5.counters.wakeups, 1);
    assert_eq!(p5.sent_decisions.len(), 2);
    assert!(p5.budget_deferral.is_none());
    assert!(!serde_json::to_string(&p5)?.contains("budget_deferral"));
    assert_eq!(
        h.dispatcher.batches().len(),
        usize::from(mode == RunMode::Live)
    );
    let persisted = h.store.load_state()?.ok_or("expected state after Monday")?;
    assert_eq!(extract_wakeup_timestamps(&persisted)?.len(), 1);
    Ok(())
}

#[test]
fn live_dispatch_exceeds_former_count_caps_but_keeps_usage_guard_and_debounce()
-> Result<(), Box<dyn Error>> {
    assert_dispatch_exceeds_former_count_caps(RunMode::Live)
}

#[test]
fn dry_run_exceeds_former_count_caps_but_keeps_usage_guard_and_debounce()
-> Result<(), Box<dyn Error>> {
    assert_dispatch_exceeds_former_count_caps(RunMode::DryRun)
}

fn assert_dispatch_exceeds_former_count_caps(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let mut h = BudgetRunHarness::new("reporting-counts", "2026-12-14T08:00:00Z", mode)?;
    let _ = h.poll_low()?;
    for index in 0..4 {
        let at = h.clock.advance(Duration::from_mins(20))?;
        h.comments
            .push(comment(&format!("count-{index}"), "alice", &at)?);
        let sent = h.poll_low()?;
        assert_eq!(sent.counters.wakeups, 1, "wake-up {index}: {sent:?}");
        assert!(sent.budget_deferral.is_none());
        h.record_handled(&sent.sent_decisions, &at)?;
    }
    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    let BudgetGate::Allow { counters, .. } = evaluate_state_budget_gate(
        &persisted,
        &h.clock.now()?,
        &h.low_usage_codexbar,
        &h.policies.budget,
    )?
    else {
        return Err("counts must not block dispatch".into());
    };
    assert_eq!(counters.wakeups_today, 4);
    assert_eq!(counters.wakeups_this_week, 4);
    assert!(counters.wakeups_today > counters.daily_cap);
    assert!(counters.wakeups_this_week > counters.weekly_cap);

    let at = h.clock.advance(Duration::from_mins(20))?;
    h.comments.push(comment("usage-guard", "bob", &at)?);
    let high_usage = StubCodexbar::codex_eligible_with_cursor_usage(Ok(ok_output(
        cursor_fixture_with_grok_bot(&json!(85.0))?,
    )));
    let blocked = h.poll_with(&high_usage, &h.dispatcher)?;
    assert_eq!(blocked.counters.wakeups, 0);
    assert_eq!(
        blocked
            .budget_deferral
            .as_ref()
            .map(|deferral| deferral.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );
    let sent = h.poll_low()?;
    assert_eq!(sent.counters.wakeups, 1);
    h.record_handled(&sent.sent_decisions, &at)?;

    let at = h.clock.advance(Duration::from_mins(2))?;
    h.comments.push(comment("debounced", "carol", &at)?);
    let debounced = h.poll_low()?;
    assert_eq!(debounced.counters.wakeups, 0);
    assert_eq!(
        debounced
            .wakeup_deferral
            .as_ref()
            .map(|deferral| deferral.reason),
        Some(agent_supervisor_planning::wakeup::WakeupBlockReason::Debounce)
    );
    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 5 } else { 0 }
    );
    Ok(())
}

#[test]
fn live_dispatch_exceeds_former_weekly_cap_across_days_and_weeks() -> Result<(), Box<dyn Error>> {
    assert_weekly_counts_do_not_block_dispatch(RunMode::Live)
}

#[test]
fn dry_run_exceeds_former_weekly_cap_across_days_and_weeks() -> Result<(), Box<dyn Error>> {
    assert_weekly_counts_do_not_block_dispatch(RunMode::DryRun)
}

fn assert_weekly_counts_do_not_block_dispatch(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let mut h = BudgetRunHarness::new("weekly-counts", "2026-12-14T08:00:00Z", mode)?;
    let caps = h.policies.budget.compute_caps();
    assert_eq!(caps.weekly_cap, 2);
    assert_eq!(caps.daily_cap, 1);

    let _ = h.poll_low()?;

    let t_mon_1 = h.clock.advance(Duration::from_mins(2))?;
    h.comments.push(comment("c-mon-1", "alice", &t_mon_1)?);
    let mon_sent = h.poll_low()?;
    assert_eq!(mon_sent.counters.wakeups, 1);
    h.record_handled(&mon_sent.sent_decisions, &t_mon_1)?;

    h.clock.set(ts("2026-12-15T08:00:00Z")?)?;
    h.comments
        .push(comment("c-tue-1", "carol", &h.clock.now()?)?);
    let tue_sent = h.poll_low()?;
    assert_eq!(tue_sent.counters.wakeups, 1);
    assert_eq!(tue_sent.sent_decisions.len(), 2);
    assert!(tue_sent.budget_deferral.is_none());
    h.record_handled(&tue_sent.sent_decisions, &h.clock.now()?)?;
    let state = h.store.load_state()?.ok_or("expected Tuesday state")?;
    let tue_kinds: Vec<&str> = state
        .decisions()
        .iter()
        .filter(|d| tue_sent.sent_decisions.contains(d.id()))
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(
        tue_kinds
            .iter()
            .filter(|kind| **kind == KIND_PR_COMMENT)
            .count(),
        1
    );
    assert_eq!(
        tue_kinds
            .iter()
            .filter(|kind| **kind == KIND_DECLARED_BLOCKED)
            .count(),
        1
    );

    h.clock.set(ts("2026-12-16T08:00:00Z")?)?;
    let t_wed = h.clock.now()?;
    h.comments.push(comment("c-wed-1", "dave", &t_wed)?);
    let wed_sent = h.poll_low()?;
    assert_eq!(wed_sent.counters.wakeups, 1);
    assert!(wed_sent.budget_deferral.is_none());
    h.record_handled(&wed_sent.sent_decisions, &t_wed)?;

    let persisted = h.store.load_state()?.ok_or("expected persisted state")?;
    let direct = evaluate_state_budget_gate(
        &persisted,
        &ts("2026-12-16T08:05:00Z")?,
        &h.low_usage_codexbar,
        &h.policies.budget,
    )?;
    assert!(matches!(
        direct,
        BudgetGate::Allow { counters, .. } if counters.wakeups_this_week == 3
    ));

    h.clock.set(ts("2026-12-21T08:00:00Z")?)?;
    h.comments
        .push(comment("c-next-mon", "alice", &h.clock.now()?)?);
    let next_mon = h.poll_low()?;
    assert_eq!(next_mon.counters.wakeups, 1);
    assert_eq!(next_mon.sent_decisions.len(), 1);
    assert!(next_mon.budget_deferral.is_none());
    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 4 } else { 0 }
    );
    Ok(())
}

#[test]
fn cli_uses_configured_weekday_hours_in_run_and_preview() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("cli-window")?;
    let (state_dir, path_env) = setup_fake_cli_env(tmp.path())?;
    let config = tmp.path().join("sources.json");
    let wakeup = WakeupPolicy::default().with_weekday_hours(9, 17)?;
    fs::write(&config, json!({"planning": {"wakeup": wakeup}}).to_string())?;
    for command in ["run", "tick"] {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([
                command,
                "--dry-run",
                "--json",
                "--repo",
                "acme/service",
                "--config",
            ])
            .arg(&config)
            .arg("--state-dir")
            .arg(&state_dir)
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", &path_env)
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: RunReport = serde_json::from_slice(&out.stdout)?;
        let input = report
            .plan
            .and_then(|plan| plan.input)
            .ok_or("plan input")?;
        assert_eq!(input.policy.wakeup, wakeup, "{command}");
    }
    Ok(())
}

#[test]
fn cli_run_validates_configurable_budget_cost_flags() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("cli-budget-flags")?;
    let (state_dir, path_env) = setup_fake_cli_env(tmp.path())?;

    for cost in ["0.04", "0.06", "0.09"] {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([
                "run",
                "--dry-run",
                "--json",
                "--repo",
                "acme/service",
                "--wakeup-cost-percent",
                cost,
                "--morning-reports-cost-percent",
                "0.20",
                "--state-dir",
            ])
            .arg(&state_dir)
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", &path_env)
            .output()?;
        assert!(
            out.status.success(),
            "expected success for cost={cost}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: RunReport = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report.counters.wakeups, 0);
    }

    for args in [
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent",
            "0",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent=-0.05",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent",
            "NaN",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--morning-reports-cost-percent",
            "150",
        ],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(&args)
            .output()?;
        assert_eq!(out.status.code(), Some(1), "expected exit 1 for {args:?}");
        assert!(out.stdout.is_empty());
        assert!(!out.stderr.is_empty());
    }
    Ok(())
}
