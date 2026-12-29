use super::*;

#[test]
fn retries_after_http_failure_and_unacknowledged_timeout_follow_initial_destination_even_after_restart()
-> TestResult {
    let temp = TempRoot::new("context-isolation", "retry-isolation")?;
    let store = temp.store(RunMode::Live);
    let mut policy = two_repo_policy()?;
    policy.webhook_retry = DecisionRetryPolicy {
        ack_timeout_secs: NonZeroU32::new(60).ok_or("timeout")?,
        max_attempts: NonZeroU32::new(3).ok_or("attempts")?,
    };

    let work_status = Arc::new(AtomicU16::new(500));
    let (dispatcher, legacy_calls, work_calls) = isolated_dispatcher(Arc::clone(&work_status))?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let baseline = StaticAdapter::ok(github_adapter(
        &t0,
        vec![make_pr("example/work-api", 5, &t0, None)?],
        Vec::new(),
        Vec::new(),
    )?);
    let _ = run_pass_with_adapters(
        &store,
        t0,
        empty_herdr()?,
        &[&baseline],
        &policy,
        None,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let failing_pr = StaticAdapter::ok(github_adapter(
        &t1,
        vec![make_pr(
            "example/work-api",
            5,
            &t1,
            Some(CiConclusion::Failure),
        )?],
        Vec::new(),
        Vec::new(),
    )?);
    let err = run_pass_with_adapters(
        &store,
        t1,
        empty_herdr()?,
        &[&failing_pr],
        &policy,
        None,
        &scheduling::PlannedDispatcher(&dispatcher),
    )
    .err()
    .ok_or("expected HTTP 500 rejection")?;
    assert!(matches!(
        err,
        RunError::WebhookRejected { status_code: 500 }
    ));

    let after_500 = store.load_state()?.ok_or("state after 500")?;
    let decision = after_500.decisions().first().ok_or("pending decision")?;
    assert_eq!(decision.status(), DecisionStatus::Pending);
    assert_eq!(
        decision.webhook_route(),
        Some(&PersistedWebhookRoute::Named {
            context: NonEmptyText::parse("work")?,
            destination: NonEmptyText::parse("work_bot")?,
        })
    );

    work_status.store(200, Ordering::SeqCst);
    for ts in ["2026-12-15T14:10:00Z", "2026-12-15T14:20:00Z"] {
        let report = run_pass_with_adapters(
            &store,
            Timestamp::parse(ts)?,
            empty_herdr()?,
            &[&failing_pr],
            &policy,
            None,
            &scheduling::PlannedDispatcher(&dispatcher),
        )?;
        assert_eq!(report.sent_decisions.len(), 1);
    }
    assert_eq!(work_calls.lock().map_err(|_| "lock")?.len(), 3);
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());

    let stripped_routing = WebhookRoutingConfig::default();
    let reloaded = store.load_state()?.ok_or("reloaded state")?;
    let sent_decision = reloaded.decisions().first().ok_or("sent decision")?;
    assert_work_target(&stripped_routing, sent_decision, &reloaded, &empty_herdr()?)?;
    Ok(())
}
