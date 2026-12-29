use super::*;

#[test]
fn sent_after_30_min_obsoletes_with_zero_resend_when_pr_event_resolved()
-> Result<(), Box<dyn Error>> {
    let tmp = temp_dir("sent-30m-obsolete-zero-resend")?;
    let store = tmp.store(RunMode::Live);
    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(
        200,
        "OK",
        "{\"accepted\":true}",
    )])?;
    let dispatcher = dispatcher_for_server(
        &server.url("/hook"),
        &ephemeral_test_key("obsolete"),
        Duration::from_secs(5),
    )?;
    let clock = ManualClock::new(ts("2026-12-15T14:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &dispatcher)?;

    let t1 = clock.advance(Duration::from_mins(2))?;
    let c1 = comment("c-temp", "alice", &t1)?;
    let sent = run_pr_pass(&store, &t1, Vec::new(), vec![c1], &dispatcher)?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(server.requests().len(), 1);
    let decision_id = sent
        .sent_decisions
        .first()
        .ok_or("expected sent decision")?
        .clone();

    let t2 = clock.advance(DEFAULT_SENT_ACK_TIMEOUT)?;
    let after_30m = run_pr_pass(&store, &t2, Vec::new(), Vec::new(), &dispatcher)?;
    assert_eq!(after_30m.counters.wakeups, 0);
    assert_eq!(after_30m.obsoleted_decisions, vec![decision_id.clone()]);
    assert!(after_30m.sent_decisions.is_empty());
    assert!(after_30m.pending_decisions.is_empty());
    assert_eq!(server.requests().len(), 1);

    let persisted = store.load_state()?.ok_or("expected state")?;
    assert!(persisted.active_decision(&decision_id).is_none());
    assert_eq!(
        persisted
            .historical_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn sent_after_30_min_defers_without_obsoleting_or_resending_on_degraded_scope()
-> Result<(), Box<dyn Error>> {
    let tmp = temp_dir("sent-30m-degraded")?;
    let store = tmp.store(RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let dispatcher = dispatcher_for_server(
        &server.url("/hook"),
        &ephemeral_test_key("degraded"),
        Duration::from_secs(5),
    )?;
    let clock = ManualClock::new(ts("2026-12-15T14:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &dispatcher)?;

    let t1 = clock.advance(Duration::from_mins(2))?;
    let c1 = comment("c-deg", "alice", &t1)?;
    let _ = run_pr_pass(&store, &t1, Vec::new(), vec![c1], &dispatcher)?;
    assert_eq!(server.requests().len(), 1);

    let t2 = clock.advance(DEFAULT_SENT_ACK_TIMEOUT)?;
    let partial_err = PartialError::new(
        PartialErrorScope::PullRequest {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(42)?,
        },
        Some(ErrorCode::parse("graphql_partial")?),
        NonEmptyText::parse("Transient error")?,
    );
    let degraded_snapshot = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: t2.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            25,
            Some(4800),
            Some(5000),
            Some(ts("2026-12-31T23:59:59Z")?),
        )?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: vec![partial_err],
    })?;
    let degraded_pass = run_pass(
        &store,
        t2,
        &herdr,
        &StubAdapter::ok(degraded_snapshot),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(degraded_pass.counters.wakeups, 0);
    assert_eq!(degraded_pass.counters.decisions_obsoleted, 0);
    assert_eq!(degraded_pass.counters.decisions_deferred, 1);
    assert_eq!(degraded_pass.pending_decisions.len(), 1);
    assert_eq!(server.requests().len(), 1);
    Ok(())
}
