use super::*;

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
    assert_eq!(tue_sent.sent_decisions.len(), 1);
    assert!(tue_sent.budget_deferral.is_none());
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
    assert!(!tue_kinds.contains(&KIND_DECLARED_BLOCKED));
    h.record_handled(&tue_sent.sent_decisions, &h.clock.now()?)?;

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
