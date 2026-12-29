use super::*;

#[test]
fn mixed_batch_splits_destinations_and_retires_absent_agent_notifications() -> TestResult {
    let temp = TempRoot::new("context-isolation", "mixed-batch")?;
    let store = temp.store(RunMode::Live);
    let policy = two_repo_policy()?;
    let (dispatcher, legacy_calls, work_calls) = isolated_dispatcher(ok_status())?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let baseline_adapter = StaticAdapter::ok(github_adapter(
        &t0,
        vec![
            make_pr("example/personal-app", 1, &t0, None)?,
            make_pr("example/work-api", 2, &t0, None)?,
        ],
        Vec::new(),
        Vec::new(),
    )?);
    let _ = run_pass_with_adapters(
        &store,
        t0.clone(),
        empty_herdr()?,
        &[&baseline_adapter],
        &policy,
        None,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    let orphan_id = DecisionId::parse("dec-mixed-orphan")?;
    let mut seeded = store.load_state()?.ok_or("state")?;
    seeded.insert_pending_decision(DecisionRecord::new_pending(
        orphan_id.clone(),
        DecisionKind::parse("declared_blocked")?,
        vec!["herdr:status=blocked:seq=9:terminal=term_missing".parse()?],
        NonEmptyText::parse("Orphan alert")?,
        t0,
    )?)?;
    save_state(&store, &seeded)?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let diff_adapter = StaticAdapter::ok(github_adapter(
        &t1,
        vec![
            make_pr("example/personal-app", 1, &t1, Some(CiConclusion::Failure))?,
            make_pr("example/work-api", 2, &t1, Some(CiConclusion::Failure))?,
        ],
        Vec::new(),
        Vec::new(),
    )?);
    let report = run_pass_with_adapters(
        &store,
        t1,
        empty_herdr()?,
        &[&diff_adapter],
        &policy,
        None,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    assert_eq!(report.webhook_deliveries.len(), 2);
    assert!(report.blocked_webhooks.is_empty());
    assert!(report.obsoleted_decisions.contains(&orphan_id));

    let l_calls = legacy_calls.lock().map_err(|_| "lock")?.clone();
    let w_calls = work_calls.lock().map_err(|_| "lock")?.clone();
    assert_eq!(l_calls.len(), 1);
    assert_eq!(w_calls.len(), 1);
    assert_eq!(
        l_calls
            .first()
            .map(|c| (c.url.as_str(), c.payload.decision_count)),
        Some(("https://legacy.example.invalid/hook", 1))
    );
    assert_eq!(
        w_calls
            .first()
            .map(|c| (c.url.as_str(), c.payload.decision_count)),
        Some(("https://work.example.invalid/hook", 1))
    );
    assert_ne!(
        l_calls
            .first()
            .and_then(|c| c.payload.decisions.first())
            .map(|d| &d.id),
        w_calls
            .first()
            .and_then(|c| c.payload.decisions.first())
            .map(|d| &d.id),
    );
    Ok(())
}

#[test]
fn dispatcher_rejects_direct_mixed_destination_batch_before_sending() -> TestResult {
    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let (dispatcher, legacy_calls, work_calls) = isolated_dispatcher(ok_status())?;
    let direct_mixed_batch = WakeupBatch {
        evaluated_at: t1.clone(),
        route: sample_route(),
        decisions: vec![
            DecisionRecord::new_pending(
                DecisionId::parse("mix-p")?,
                DecisionKind::parse("ci_failure")?,
                vec![
                    "github:example/personal-app#1:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        .parse()?,
                ],
                NonEmptyText::parse("Personal")?,
                t1.clone(),
            )?,
            DecisionRecord::new_pending(
                DecisionId::parse("mix-w")?,
                DecisionKind::parse("ci_failure")?,
                vec![
                    "github:example/work-api#2:head=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                        .parse()?,
                ],
                NonEmptyText::parse("Work")?,
                t1,
            )?,
        ],
    };
    assert!(
        dispatcher
            .dispatch_to_target(
                &WebhookRouteTarget::Named {
                    context: "work".to_owned(),
                    destination: "work_bot".to_owned(),
                },
                &direct_mixed_batch
            )
            .is_err()
    );
    assert!(
        dispatcher
            .dispatch_to_target(&WebhookRouteTarget::Legacy, &direct_mixed_batch)
            .is_err()
    );
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}
