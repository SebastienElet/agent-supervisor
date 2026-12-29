use super::*;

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
