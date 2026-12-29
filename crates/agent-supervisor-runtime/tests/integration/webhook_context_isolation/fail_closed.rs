use super::*;

#[test]
fn unavailable_named_destination_fails_closed_without_legacy_fallback() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = RoutedWebhookDispatcher::new(
        two_named_contexts_routing(),
        Some(recording_webhook_dispatcher(
            "https://legacy.example.invalid/hook",
            "secret-legacy",
            ok_status(),
            &legacy_calls,
        )?),
        BTreeMap::new(),
    );
    let decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-unavail")?,
        DecisionKind::parse("ci_intervention")?,
        vec!["github:example/work-api#8:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?],
        NonEmptyText::parse("CI failed")?,
        t0.clone(),
    )?;
    let batch = WakeupBatch {
        evaluated_at: t0,
        route: sample_route(),
        decisions: vec![decision],
    };

    let err = dispatcher
        .dispatch_to_target(
            &WebhookRouteTarget::Named {
                context: "work".to_owned(),
                destination: "work_bot".to_owned(),
            },
            &batch,
        )
        .err()
        .ok_or("expected unavailable destination error")?;
    assert!(err.to_string().contains("work_bot"), "{err}");
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn unrouted_dispatch_call_fails_closed_when_context_destinations_are_configured() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-direct-dispatch-bypass")?,
        DecisionKind::parse("ci_intervention")?,
        vec!["github:example/work-api#9:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?],
        NonEmptyText::parse("CI failed")?,
        t0.clone(),
    )?;
    let batch = WakeupBatch {
        evaluated_at: t0,
        route: sample_route(),
        decisions: vec![decision],
    };

    let (dispatcher, legacy_calls, work_calls) = isolated_dispatcher(ok_status())?;

    assert!(dispatcher.dispatch(&batch).is_err());
    assert!(dispatcher.dispatch_with_receipt(&batch).is_err());
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn dispatch_to_target_rejects_unstamped_herdr_or_linear_decisions_when_isolated() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let (dispatcher, legacy_calls, work_calls) = isolated_dispatcher(ok_status())?;

    for decision in [
        herdr_blocked_decision("dec-unstamped-herdr", 1, "term_any", &t0)?,
        make_linear_decision("dec-unstamped-linear", "lin-999", &t0)?,
    ] {
        let batch = WakeupBatch {
            evaluated_at: t0.clone(),
            route: sample_route(),
            decisions: vec![decision],
        };
        assert!(
            dispatcher
                .dispatch_to_target(&WebhookRouteTarget::Legacy, &batch)
                .is_err()
        );
        assert!(
            dispatcher
                .dispatch_to_target(
                    &WebhookRouteTarget::Named {
                        context: "work".to_owned(),
                        destination: "work_bot".to_owned(),
                    },
                    &batch
                )
                .is_err()
        );
    }
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}
