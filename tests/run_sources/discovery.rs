use super::*;

#[test]
fn discovery_and_repository_reads_share_budget_and_preserve_facts_on_exhaustion()
-> Result<(), Box<dyn Error>> {
    for budget in ["1", "3", "9"] {
        let harness = Harness::new()?;
        let _ = harness.report(&["--bitbucket-discover"])?;
        let store = StateStore::new(harness.0.join("state"), RunMode::DryRun);
        let before = store.load_state()?.ok_or("before")?;
        fs::remove_file(harness.0.join("calls"))?;
        harness.make_due()?;
        let exhausted =
            harness.report(&["--bitbucket-discover", "--max-requests-per-pass", budget])?;
        assert_eq!(exhausted.counters.events_detected, 0);
        assert!(!exhausted.partial_errors.is_empty());
        let after = store.load_state()?.ok_or("after")?;
        let bitbucket = after
            .adapter_memory(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?;
        assert_eq!(
            bitbucket.events,
            before
                .adapter_memory(AdapterId::Bitbucket)
                .ok_or("Bitbucket")?
                .events
        );
        assert_eq!(bitbucket.api_consumption.consumed().to_string(), budget);
        assert_eq!(
            fs::read_to_string(harness.0.join("calls"))?
                .lines()
                .count()
                .to_string(),
            budget
        );
    }
    let harness = Harness::new()?;
    for args in [
        vec!["--poll-interval-secs", "0"],
        vec!["--requests-per-hour", "1001"],
        vec!["--max-requests-per-pass", "0"],
        vec![
            "--poll-interval-secs",
            "120",
            "--max-requests-per-pass",
            "100",
        ],
    ] {
        let mut flags = vec!["--bitbucket-discover"];
        flags.extend(args);
        assert!(!harness.run(&flags)?.status.success());
        assert!(!harness.0.join("calls").exists());
    }
    Ok(())
}

#[test]
fn incomplete_discovery_preserves_previous_facts_and_ignores_non_authored_or_closed_prs()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let _ = harness.report(&["--bitbucket-discover"])?;
    let original = harness.response_values()?;
    let discovery = "/workspaces/acme-corp/pullrequests/%7Buser-id%7D?state=OPEN&pagelen=100";
    for (path, response) in [
        ("/user", json!({"uuid":null})),
        (
            "/user/workspaces?pagelen=100",
            json!({"values":[],"next":"https://api.bitbucket.org/2.0/more"}),
        ),
        (
            discovery,
            json!({"values":[],"next":"https://api.bitbucket.org/2.0/more"}),
        ),
        (
            discovery,
            json!({"values":[{"state":"OPEN","author":{"uuid":"{user-id}"},"destination":null}]}),
        ),
        (discovery, json!({"error":{"message":"unavailable"}})),
    ] {
        let mut responses = original.clone();
        *responses.get_mut(path).ok_or("response")? = response;
        harness.responses(&responses)?;
        harness.make_due()?;
        let report = harness.report(&["--bitbucket-discover", "--linear-team", "ENG"])?;
        assert_eq!(report.counters.events_detected, 0);
        assert!(!report.partial_errors.is_empty());
        let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
            .load_state()?
            .ok_or("state")?;
        assert_eq!(
            state
                .adapter_memory(AdapterId::Bitbucket)
                .ok_or("Bitbucket")?
                .pull_requests()
                .count(),
            2
        );
        assert_eq!(
            state
                .adapter_memory(AdapterId::Linear)
                .ok_or("Linear")?
                .tickets()
                .count(),
            1
        );
    }
    let mut responses = original;
    *responses.get_mut(discovery).ok_or("discovery")? = json!({"values":[
        {"state":"OPEN","author":{"uuid":"{someone-else}"}},
        {"state":"MERGED","author":{"uuid":"{user-id}"}}
    ]});
    harness.responses(&responses)?;
    harness.make_due()?;
    assert!(
        harness
            .report(&["--bitbucket-discover"])?
            .partial_errors
            .is_empty()
    );
    let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("state")?;
    assert!(
        state
            .adapter_memory(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?
            .pull_requests()
            .next()
            .is_none()
    );
    Ok(())
}
