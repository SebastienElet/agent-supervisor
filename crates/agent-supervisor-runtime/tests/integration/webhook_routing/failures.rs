use super::*;

#[test]
fn ambiguous_repository_across_two_destinations_fails_closed_before_sending() -> TestResult {
    let temp = TempRoot::new("routing", "ambiguous")?;
    let store = temp.store(RunMode::Live);
    let policy = two_repo_policy()?;

    let mut routing = two_context_routing();
    routing
        .contexts
        .get_mut("personal")
        .and_then(|forges| forges.get_mut(&WorkflowForge::Github))
        .ok_or("personal scope")?
        .repos
        .push("acme/work-api".to_owned());

    let sent_calls = Arc::new(Mutex::new(Vec::new()));
    let mut destinations = BTreeMap::new();
    for (name, host) in [("personal_bot", "personal"), ("work_bot", "work")] {
        destinations.insert(
            name.to_owned(),
            make_recording_dispatcher(
                &format!("https://{host}.example.invalid/hook"),
                &format!("secret-{name}"),
                200,
                &sent_calls,
            )?,
        );
    }
    let dispatcher = RoutedWebhookDispatcher::new(routing, None, destinations);
    let err =
        run_two_pr_failure_sequence(&store, &policy, &scheduling::PlannedDispatcher(&dispatcher))?
            .err()
            .ok_or("expected ambiguity error")?;
    assert!(err.to_string().contains("ambiguous"), "{err}");
    assert!(sent_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn partial_failure_preserves_first_accepted_delivery_and_rolls_back_second() -> TestResult {
    let temp = TempRoot::new("routing", "partial-failure")?;
    let store = temp.store(RunMode::Live);
    let policy = two_repo_policy()?;

    let personal_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let mut destinations = BTreeMap::new();
    destinations.insert(
        "personal_bot".to_owned(),
        make_recording_dispatcher(
            "https://personal.example.invalid/hook",
            "secret-personal",
            200,
            &personal_calls,
        )?,
    );
    destinations.insert(
        "work_bot".to_owned(),
        make_recording_dispatcher(
            "https://work.example.invalid/hook",
            "secret-work",
            500,
            &work_calls,
        )?,
    );
    let dispatcher = RoutedWebhookDispatcher::new(two_context_routing(), None, destinations);
    let err =
        run_two_pr_failure_sequence(&store, &policy, &scheduling::PlannedDispatcher(&dispatcher))?
            .err()
            .ok_or("expected work_bot rejection")?;
    assert!(matches!(
        err,
        RunError::WebhookRejected { status_code: 500 }
    ));

    let state = store.load_state()?.ok_or("state")?;
    let sent = state
        .decisions()
        .iter()
        .filter(|d| d.status() == DecisionStatus::Sent)
        .count();
    let pending = state
        .decisions()
        .iter()
        .filter(|d| d.status() == DecisionStatus::Pending)
        .count();
    assert_eq!(sent, 1);
    assert_eq!(pending, 1);
    Ok(())
}
