use super::*;

#[test]
fn config_without_per_context_destinations_preserves_legacy_behavior() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let state = MachineState::empty(RunMode::Live, t0.clone());
    let herdr = empty_herdr()?;
    let routing = WebhookRoutingConfig {
        contexts: BTreeMap::from([("personal".to_owned(), github_scope("example/personal-app"))]),
        ..WebhookRoutingConfig::default()
    };

    let orphan = DecisionRecord::new_pending(
        DecisionId::parse("dec-legacy-orphan")?,
        DecisionKind::parse("declared_blocked")?,
        vec!["herdr:status=blocked:seq=1:terminal=term_any".parse()?],
        NonEmptyText::parse("Blocked")?,
        t0.clone(),
    )?;
    assert_eq!(
        routing.resolve_decision_target(&orphan, &state, &herdr)?,
        WebhookRouteTarget::Legacy
    );

    let linear = DecisionRecord::new_pending(
        DecisionId::parse("dec-legacy-linear")?,
        DecisionKind::parse("ticket_update")?,
        vec!["linear:lin-99:state=todo:updated=2026-12-15T14:00:00Z".parse()?],
        NonEmptyText::parse("Ticket")?,
        t0.clone(),
    )?;
    assert_eq!(
        routing.resolve_decision_target(&linear, &state, &herdr)?,
        WebhookRouteTarget::Legacy
    );

    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = RoutedWebhookDispatcher::new(
        routing,
        Some(recording_webhook_dispatcher(
            "https://legacy.example.invalid/hook",
            "secret-legacy",
            ok_status(),
            &legacy_calls,
        )?),
        BTreeMap::new(),
    );
    let batch = WakeupBatch {
        evaluated_at: t0,
        route: sample_route(),
        decisions: vec![orphan],
    };
    assert_eq!(dispatcher.dispatch(&batch)?, WakeupOutcome::Sent);
    assert_eq!(legacy_calls.lock().map_err(|_| "lock")?.len(), 1);
    Ok(())
}

#[test]
fn rejected_notification_stays_in_its_context_and_is_not_replayed_after_agent_closes() -> TestResult
{
    let temp = TempRoot::new("context-isolation", "notif-retry")?;
    let store = temp.store(RunMode::Live);
    let policy = two_repo_policy()?;
    let work_status = Arc::new(AtomicU16::new(500));
    let (dispatcher, legacy_calls, work_calls) = isolated_dispatcher(Arc::clone(&work_status))?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let alert_id = DecisionId::parse("dec-notif-retry")?;
    let mut initial = MachineState::empty(RunMode::Live, t0.clone());
    initial.upsert_adapter(github_adapter(&t0, Vec::new(), Vec::new(), Vec::new())?);
    initial.insert_pending_decision(DecisionRecord::new_pending(
        alert_id.clone(),
        DecisionKind::parse("declared_blocked")?,
        vec!["herdr:status=blocked:seq=1:terminal=term_work_ephemeral".parse()?],
        NonEmptyText::parse("Workflow requires human intervention")?,
        t0,
    )?)?;
    initial.set_decision_human_context(
        &alert_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("session:term_work_ephemeral")?,
            question: Some(NonEmptyText::parse("Which configuration should I use?")?),
            explicit: true,
        },
    )?;
    save_state(&store, &initial)?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let adapter = StaticAdapter::ok(github_adapter(&t1, Vec::new(), Vec::new(), Vec::new())?);
    let live_herdr = herdr_snapshot(vec![blocked_agent(
        "term_work_ephemeral",
        "ws_work",
        Some("example/work-api"),
        None,
    )?])?;
    let err = run_pass_with_adapters(
        &store,
        t1,
        live_herdr,
        &[&adapter],
        &policy,
        None,
        &dispatcher,
    )
    .err()
    .ok_or("expected HTTP 500 rejection on initial notification")?;
    assert!(matches!(
        err,
        RunError::WebhookRejected { status_code: 500 }
    ));
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());

    work_status.store(200, Ordering::SeqCst);
    let t2 = Timestamp::parse("2026-12-15T14:10:00Z")?;
    let adapter2 = StaticAdapter::ok(github_adapter(&t2, Vec::new(), Vec::new(), Vec::new())?);
    let retry_report = run_pass_with_adapters(
        &store,
        t2,
        empty_herdr()?,
        &[&adapter2],
        &policy,
        None,
        &dispatcher,
    )?;
    assert!(retry_report.sent_decisions.is_empty());
    assert!(retry_report.obsoleted_decisions.contains(&alert_id));
    assert_eq!(work_calls.lock().map_err(|_| "lock")?.len(), 1);
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}
