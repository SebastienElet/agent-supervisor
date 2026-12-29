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
        let failing = RecordingDispatcher::failing_webhook(503);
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
