use super::*;

#[test]
fn unrecoverable_origin_blocks_delivery_preserves_decision_and_records_local_trace() -> TestResult {
    let temp = TempRoot::new("context-isolation", "unrecoverable-origin")?;
    let store = temp.store(RunMode::Live);
    let policy = two_repo_policy()?;
    let (dispatcher, legacy_calls, work_calls) = isolated_dispatcher(ok_status())?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let orphan_id = DecisionId::parse("dec-orphan-alert")?;
    let mut initial_state = MachineState::empty(RunMode::Live, t0.clone());
    initial_state.upsert_adapter(github_adapter(&t0, Vec::new(), Vec::new(), Vec::new())?);
    initial_state.insert_pending_decision(DecisionRecord::new_pending(
        orphan_id.clone(),
        DecisionKind::parse("declared_blocked")?,
        vec!["herdr:status=blocked:seq=1:terminal=term_unknown".parse()?],
        NonEmptyText::parse("Workflow requires human intervention")?,
        t0,
    )?)?;
    initial_state.set_decision_human_context(
        &orphan_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("session:term_unknown")?,
            question: Some(NonEmptyText::parse("Which option should I use?")?),
            explicit: true,
        },
    )?;
    save_state(&store, &initial_state)?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let adapter = StaticAdapter::ok(github_adapter(&t1, Vec::new(), Vec::new(), Vec::new())?);
    let scope = BlockedScope::from_repositories([RepositoryId::parse("example/unmapped")?]);
    let report = run_pass_with_adapters(
        &store,
        t1.clone(),
        herdr_snapshot(vec![blocked_agent(
            "term_unknown",
            "ws_unknown",
            Some("example/unmapped"),
            None,
        )?])?,
        &[&adapter],
        &policy,
        Some(&scope),
        &dispatcher,
    )?;

    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(report.webhook_deliveries.is_empty());
    assert_eq!(report.counters.wakeups, 0);
    assert_eq!(report.blocked_webhooks.len(), 1);
    let blocked = report.blocked_webhooks.first().ok_or("blocked record")?;
    assert_eq!(blocked.decision_id, orphan_id);
    assert!(
        blocked.reason.contains("outside declared webhook contexts"),
        "{}",
        blocked.reason
    );

    let persisted = store.load_state()?.ok_or("persisted state")?;
    let decision = persisted
        .active_decision(&orphan_id)
        .ok_or("decision must not be lost")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    assert!(
        decision
            .transitions()
            .last()
            .and_then(|tr| tr.reason())
            .is_some_and(|reason| reason.as_str().contains("Webhook delivery blocked"))
    );

    let observations = Observations::load(store.paths())?;
    let last_pass = observations.passes.last().ok_or("last pass")?;
    assert_eq!(last_pass.blocked_webhooks.len(), 1);

    let snapshot = read_snapshot_at(&store, Some(t1.as_str()))?;
    assert_eq!(snapshot.blocked_webhooks.len(), 1);
    assert_eq!(
        snapshot
            .status
            .get("blocked_webhooks")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    Ok(())
}
