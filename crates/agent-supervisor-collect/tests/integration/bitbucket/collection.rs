use super::*;

#[test]
fn cloud_comments_and_tasks_preserve_integer_ids_above_javascript_precision()
-> Result<(), Box<dyn Error>> {
    let result = digest_bitbucket(
        &config()?,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &FixtureTransport::cloud()?,
    )?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    let events: Vec<String> = result.event_ids().iter().map(ToString::to_string).collect();
    assert!(events.contains(&"bitbucket:acme/service#42:comment=9007199254740993".to_owned()));
    assert!(events.contains(&"bitbucket:acme/service#42:task=9223372036854775807:open".to_owned()));
    assert!(events.contains(&"bitbucket:acme/service#42:comment=9007199254740994".to_owned()));
    let serialized = serde_json::to_string(&result)?;
    let roundtrip: AdapterResult = serde_json::from_str(&serialized)?;
    assert_eq!(roundtrip, result);
    for event in result.event_ids() {
        assert_eq!(event.to_string().parse::<EventId>()?, event);
    }
    Ok(())
}

#[test]
fn cloud_pipelines_keep_uuid_build_number_and_request_cost() -> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    transport
        .first_mut(PRS)?
        .as_object_mut()
        .ok_or("PR object")?
        .insert(
            "destination".to_owned(),
            serde_json::json!({"branch": {"name": "develop"}}),
        );
    let result = collect(&transport)?;
    assert!(!result.is_partial());
    assert_eq!(result.api_consumption().unit(), ConsumptionUnit::Requests);
    assert_eq!(result.api_consumption().consumed(), 6);
    assert_eq!(result.api_consumption().remaining(), None);
    assert_eq!(
        result
            .api_consumption()
            .limit()
            .map(std::num::NonZeroU64::get),
        Some(1000)
    );
    let pr = result.pull_requests().first().ok_or("missing PR")?;
    assert_eq!(pr.updated_at().as_str(), "2026-12-16T11:00:00.123456Z");
    assert_eq!(
        pr.destination_branch()
            .map(agent_supervisor_domain::NonEmptyText::as_str),
        Some("develop")
    );
    assert!(
        pr.ci_runs()
            .iter()
            .any(|run| run.name().as_str() == "Pipeline #4294967297")
    );
    assert!(events(&result).contains(&"bitbucket:acme/service#42:ci=pipeline/%7B11111111-2222-3333-4444-555555555555%7D/2026-12-16T11%3A01%3A00Z:attempt=1:success".to_owned()));
    assert_eq!(
        *transport.calls.borrow(),
        [PRS, STATUSES, PIPELINES, COMMENTS, TASKS, STEPS]
    );
    assert!(
        reconcile_snapshot(&snapshot(&result), &result)
            .new_events
            .is_empty()
    );
    Ok(())
}

#[test]
fn commit_status_identity_tracks_key_state_and_updated_on() -> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let before = collect(&transport)?;
    assert!(events(&before).contains(&"bitbucket:acme/service#42:ci=status/tests%3Aunit/SUCCESSFUL/2026-12-16T11%3A01%3A00Z:attempt=1:success".to_owned()));
    *transport
        .first_mut(STATUSES)?
        .get_mut("updated_on")
        .ok_or("missing field")? = "2026-12-16T11:02:00+00:00".into();
    let after = collect(&transport)?;
    let new_events = reconcile_snapshot(&snapshot(&before), &after).new_events;
    assert_eq!(new_events.len(), 1);
    assert_eq!(new_events.first().map(ToString::to_string), Some("bitbucket:acme/service#42:ci=status/tests%3Aunit/SUCCESSFUL/2026-12-16T11%3A02%3A00Z:attempt=1:success".to_owned()));
    *transport
        .first_mut(STATUSES)?
        .get_mut("state")
        .ok_or("missing field")? = "FAILED".into();
    let failed = collect(&transport)?;
    assert!(
        events(&failed)
            .iter()
            .any(|event| event.ends_with("/FAILED/2026-12-16T11%3A02%3A00Z:attempt=1:failure"))
    );
    *transport
        .first_mut(STATUSES)?
        .get_mut("key")
        .ok_or("missing field")? = "other".into();
    assert!(
        events(&collect(&transport)?)
            .iter()
            .any(|event| event.contains("ci=status/other/FAILED/"))
    );
    Ok(())
}

#[test]
fn completed_step_retry_in_same_pipeline_emits_event_even_with_same_conclusion()
-> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let before = collect(&transport)?;
    *transport.response_mut(STEPS)? = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/bitbucket_step_retry.json"
    ))?;
    let after = collect(&transport)?;
    assert!(!after.is_partial());
    let new_events = reconcile_snapshot(&snapshot(&before), &after).new_events;
    assert_eq!(new_events.len(), 1);
    assert_eq!(new_events.first().map(ToString::to_string), Some("bitbucket:acme/service#42:ci=step/%7B11111111-2222-3333-4444-555555555555%7D/%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D/2026-12-16T11%3A10%3A00Z:attempt=2:success".to_owned()));
    transport
        .first_mut(STEPS)?
        .as_object_mut()
        .ok_or("step object")?
        .remove("run_number");
    let without_counter = collect(&transport)?;
    assert_eq!(
        reconcile_snapshot(&snapshot(&before), &without_counter)
            .new_events
            .len(),
        1
    );
    assert!(
        events(&without_counter)
            .iter()
            .any(|event| event.contains("11%3A10%3A00Z:attempt=1:success"))
    );
    Ok(())
}

#[test]
fn queued_and_running_ci_do_not_emit_completion_events() -> Result<(), Box<dyn Error>> {
    for state in ["PENDING", "IN_PROGRESS"] {
        let mut transport = FixtureTransport::cloud()?;
        *transport
            .first_mut(STATUSES)?
            .get_mut("state")
            .ok_or("missing field")? = state.into();
        *transport
            .first_mut(PIPELINES)?
            .get_mut("state")
            .ok_or("missing field")? = serde_json::json!({"name":state});
        *transport
            .first_mut(STEPS)?
            .get_mut("state")
            .ok_or("missing field")? = serde_json::json!({"name":state});
        let result = collect(&transport)?;
        assert!(!result.is_partial(), "{:?}", result.partial_errors());
        assert!(
            !result
                .event_ids()
                .iter()
                .any(|event| matches!(event, EventId::CiRun { .. }))
        );
        let expected = if state == "PENDING" {
            CiStatus::Queued
        } else {
            CiStatus::InProgress
        };
        assert!(
            result
                .pull_requests()
                .iter()
                .flat_map(agent_supervisor_domain::PullRequest::ci_runs)
                .all(|run| run.status() == expected && run.conclusion().is_none())
        );
    }
    Ok(())
}

#[test]
fn task_resolution_changes_event_but_comment_edits_do_not() -> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let before = collect(&transport)?;
    *transport
        .first_mut(TASKS)?
        .get_mut("state")
        .ok_or("missing field")? = "RESOLVED".into();
    *transport
        .first_mut(COMMENTS)?
        .get_mut("updated_on")
        .ok_or("missing field")? = "2026-12-16T11:59:00Z".into();
    let result = collect(&transport)?;
    let new_events = reconcile_snapshot(&snapshot(&before), &result).new_events;
    assert_eq!(new_events.len(), 1);
    assert_eq!(
        new_events.first().map(ToString::to_string),
        Some("bitbucket:acme/service#42:task=9223372036854775807:resolved".to_owned())
    );
    Ok(())
}

#[test]
fn invalid_nested_facts_suppress_entire_pr_and_preserve_previous_snapshot()
-> Result<(), Box<dyn Error>> {
    let good = collect(&FixtureTransport::cloud()?)?;
    for (path, field, invalid) in [
        (STATUSES, "state", serde_json::json!("FUTURE_STATE")),
        (STATUSES, "key", serde_json::json!(null)),
        (STATUSES, "updated_on", serde_json::json!("not a date")),
        (
            COMMENTS,
            "id",
            serde_json::json!(9_223_372_036_854_775_808_u64.to_string()),
        ),
        (COMMENTS, "id", serde_json::json!(9_007_199_254_740_992.0)),
        (COMMENTS, "id", serde_json::json!(-1)),
        (COMMENTS, "user", serde_json::json!(null)),
        (
            COMMENTS,
            "updated_on",
            serde_json::json!("2020-01-01T00:00:00Z"),
        ),
        (COMMENTS, "deleted", serde_json::json!(null)),
        (TASKS, "id", serde_json::json!(0)),
        (TASKS, "state", serde_json::json!("unknown")),
        (TASKS, "content", serde_json::json!(null)),
        (STEPS, "run_number", serde_json::json!(4_294_967_296_u64)),
        (STEPS, "run_number", serde_json::json!(0)),
        (STEPS, "started_on", serde_json::json!(null)),
        (STEPS, "completed_on", serde_json::json!(null)),
        (PIPELINES, "uuid", serde_json::json!(null)),
        (PIPELINES, "build_number", serde_json::json!(0)),
        (
            PIPELINES,
            "target",
            serde_json::json!({"commit":{"hash":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}),
        ),
    ] {
        let mut transport = FixtureTransport::cloud()?;
        *transport
            .first_mut(path)?
            .get_mut(field)
            .ok_or("missing field")? = invalid;
        let result = collect(&transport)?;
        assert!(result.pull_requests().is_empty(), "{path} {field}");
        assert!(result.event_ids().is_empty());
        assert!(matches!(
            result
                .partial_errors()
                .first()
                .map(agent_supervisor_domain::PartialError::scope),
            Some(PartialErrorScope::PullRequest { .. })
        ));
        let reconciled = reconcile_snapshot(&snapshot(&good), &result);
        assert!(reconciled.new_events.is_empty());
        assert_eq!(reconciled.snapshot.pull_requests, good.pull_requests());
    }
    Ok(())
}

#[test]
fn duplicate_identifiers_are_rejected_at_their_scope() -> Result<(), Box<dyn Error>> {
    for path in [PRS, STATUSES, COMMENTS, TASKS, STEPS, PIPELINES] {
        let mut transport = FixtureTransport::cloud()?;
        let duplicate = transport.first_mut(path)?.clone();
        transport
            .response_mut(path)?
            .get_mut("values")
            .ok_or("values")?
            .as_array_mut()
            .ok_or("values")?
            .push(duplicate);
        let result = collect(&transport)?;
        assert!(result.is_partial(), "{path}");
        assert!(result.event_ids().is_empty(), "{path}");
    }
    Ok(())
}

#[test]
fn incomplete_pages_are_not_mistaken_for_empty_or_complete_facts() -> Result<(), Box<dyn Error>> {
    for path in [PRS, STATUSES, PIPELINES, STEPS, COMMENTS, TASKS] {
        let mut transport = FixtureTransport::cloud()?;
        transport
            .response_mut(path)?
            .as_object_mut()
            .ok_or("page")?
            .insert("next".to_owned(), "https://untrusted.invalid/next".into());
        let result = collect(&transport)?;
        assert!(result.is_partial(), "{path}");
        assert!(result.event_ids().is_empty());
        assert!(
            !transport
                .calls
                .borrow()
                .iter()
                .any(|path| path.contains("untrusted"))
        );
    }
    let mut transport = FixtureTransport::cloud()?;
    *transport.response_mut(PRS)? = serde_json::json!({"values":[]});
    let result = collect(&transport)?;
    assert!(!result.is_partial());
    assert!(result.pull_requests().is_empty());
    assert_eq!(result.api_consumption().consumed(), 1);
    for invalid in [
        serde_json::json!(null),
        serde_json::json!({}),
        serde_json::json!({"error":{"message":"denied"}}),
        serde_json::json!({"values":null}),
    ] {
        *transport.response_mut(PRS)? = invalid;
        let result = collect(&transport)?;
        assert!(result.is_partial());
        assert!(matches!(
            result
                .partial_errors()
                .first()
                .map(agent_supervisor_domain::PartialError::scope),
            Some(PartialErrorScope::Repository { .. })
        ));
    }
    Ok(())
}

#[test]
fn polling_skips_without_sliding_last_success_time_or_duplicating_events()
-> Result<(), Box<dyn Error>> {
    let transport = FixtureTransport::cloud()?;
    let mut previous = collect(&transport)?;
    transport.calls.borrow_mut().clear();
    for time in [
        "2026-12-16T12:02:00Z",
        "2026-12-16T12:04:00Z",
        "2026-12-16T12:09:59.999999999Z",
    ] {
        let result = digest_bitbucket(
            &config()?,
            Some(&previous),
            Timestamp::parse(time)?,
            &transport,
        )?;
        assert_eq!(result.api_consumption().consumed(), 0);
        assert!(transport.calls.borrow().is_empty());
        assert_eq!(result.collected_at().as_str(), "2026-12-16T12:00:00Z");
        assert_eq!(result.pull_requests(), previous.pull_requests());
        assert!(
            reconcile_snapshot(&snapshot(&previous), &result)
                .new_events
                .is_empty()
        );
        let fresh_consumer = reconcile_snapshot(&DigestSnapshot::empty(), &result);
        assert!(fresh_consumer.skipped);
        assert!(fresh_consumer.new_events.is_empty());
        previous = result;
    }
    let result = digest_bitbucket(
        &config()?,
        Some(&previous),
        Timestamp::parse("2026-12-16T12:10:00Z")?,
        &transport,
    )?;
    assert!(!result.is_partial());
    assert_eq!(result.api_consumption().consumed(), 6);
    assert_eq!(result.collected_at().as_str(), "2026-12-16T12:10:00Z");
    Ok(())
}

#[test]
fn polling_budget_is_configurable_and_enforced_before_extra_requests() -> Result<(), Box<dyn Error>>
{
    assert_eq!(config()?.poll_interval_secs(), 600);
    for (interval, hourly, budget) in [
        (0, 1000, 1),
        (600, 0, 1),
        (600, 1000, 0),
        (120, 1000, 34),
        (600, 1001, 100),
    ] {
        assert!(config()?.with_polling(interval, hourly, budget).is_err());
    }
    let config = config()?.with_polling(120, 1000, 5)?;
    let transport = FixtureTransport::cloud()?;
    let result = digest_bitbucket(
        &config,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert_eq!(result.api_consumption().consumed(), 5);
    assert_eq!(transport.calls.borrow().len(), 5);
    assert!(result.is_partial());
    assert_eq!(result.pull_requests().len(), 1);
    let pr = result
        .pull_requests()
        .first()
        .ok_or("missing pull request")?;
    assert!(!pr.ci_runs().is_empty());
    assert_eq!(pr.comments().len(), 2);
    assert_eq!(pr.tasks().len(), 1);
    assert!(result.partial_errors().iter().any(|error| {
        error.code().map(agent_supervisor_domain::ErrorCode::as_str)
            == Some(agent_supervisor_domain::BITBUCKET_STEPS_PARTIAL)
    }));
    assert!(BitbucketConfig::new(vec![], BitbucketEdition::Cloud).is_err());
    assert!(
        BitbucketConfig::new(
            vec![RepositoryId::parse("acme/group/service")?],
            BitbucketEdition::Cloud
        )
        .is_err()
    );
    assert!(
        BitbucketConfig::new(
            vec![
                RepositoryId::parse("acme/service")?,
                RepositoryId::parse("ACME/service")?
            ],
            BitbucketEdition::Cloud
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn finished_branch_lookup_returns_merged_pr_outside_open_listing() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_collect::bitbucket::{BitbucketPassHints, digest_bitbucket_with_hints};
    use agent_supervisor_domain::PullRequestState;

    let mut transport = FixtureTransport::cloud()?;
    let mut merged = transport.first_mut(PRS)?.clone();
    *merged.get_mut("state").ok_or("state")? = serde_json::json!("MERGED");
    merged
        .pointer_mut("/source")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("source")?
        .insert(
            "branch".to_owned(),
            serde_json::json!({"name":"feature/example"}),
        );
    *transport.response_mut(PRS)? = serde_json::json!({"values":[]});
    transport.responses.as_object_mut().ok_or("responses")?.insert(
        "/repositories/acme/service/pullrequests?state=MERGED&pagelen=25&q=source.branch.name%20%3D%20%22feature%2Fexample%22".to_owned(),
        serde_json::json!({"values":[merged]}),
    );
    let hints = BitbucketPassHints {
        merge_targets: std::collections::BTreeMap::from([(
            RepositoryId::parse("acme/service")?,
            std::collections::BTreeSet::from(["branch:feature/example".to_owned()]),
        )]),
        ..BitbucketPassHints::default()
    };
    let result = digest_bitbucket_with_hints(
        &config()?,
        None,
        &hints,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert!(matches!(result.pull_requests(), [pr]
        if pr.state() == PullRequestState::Merged && pr.source_branch().is_some_and(|branch| branch.as_str() == "feature/example")));
    Ok(())
}

#[test]
fn finished_branch_lookup_resolves_abbreviated_merge_commit_and_preserves_ambiguous_matches()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_collect::bitbucket::{BitbucketPassHints, digest_bitbucket_with_hints};
    use agent_supervisor_domain::{CommitSha, NonEmptyText, PullRequestState};

    let merge_sha = "1234567890abcdef1234567890abcdef12345678";
    let short_merge = &merge_sha[..12];
    let second_merge_sha = "fedcba0987654321fedcba0987654321fedcba09";
    let mut transport = FixtureTransport::cloud()?;
    let mut first = transport.first_mut(PRS)?.clone();
    *first.get_mut("state").ok_or("state")? = serde_json::json!("MERGED");
    first
        .pointer_mut("/source")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("source")?
        .insert(
            "branch".to_owned(),
            serde_json::json!({"name": "feature/example"}),
        );
    let first_obj = first.as_object_mut().ok_or("first obj")?;
    first_obj.insert(
        "destination".to_owned(),
        serde_json::json!({"branch": {"name": "develop"}}),
    );
    first_obj.insert(
        "merge_commit".to_owned(),
        serde_json::json!({"hash": short_merge}),
    );

    let mut second = first.clone();
    *second.get_mut("id").ok_or("id")? = serde_json::json!(43);
    second.as_object_mut().ok_or("second obj")?.insert(
        "merge_commit".to_owned(),
        serde_json::json!({"hash": second_merge_sha}),
    );

    *transport.response_mut(PRS)? = serde_json::json!({"values": []});
    let endpoint = "/repositories/acme/service/pullrequests?state=MERGED&pagelen=25&q=source.branch.name%20%3D%20%22feature%2Fexample%22";
    let responses = transport.responses.as_object_mut().ok_or("responses")?;
    responses.insert(
        format!("/repositories/acme/service/commit/{short_merge}"),
        serde_json::json!({"hash": merge_sha}),
    );
    responses.insert(
        endpoint.to_owned(),
        serde_json::json!({"values": [first.clone()]}),
    );

    let hints = BitbucketPassHints {
        merge_targets: std::collections::BTreeMap::from([(
            RepositoryId::parse("acme/service")?,
            std::collections::BTreeSet::from(["branch:feature/example".to_owned()]),
        )]),
        ..BitbucketPassHints::default()
    };
    let at = Timestamp::parse("2026-12-16T12:00:00Z")?;
    let single = digest_bitbucket_with_hints(&config()?, None, &hints, at.clone(), &transport)?;
    assert!(matches!(single.pull_requests(), [pr]
        if pr.state() == PullRequestState::Merged
            && pr.destination_branch().map(NonEmptyText::as_str) == Some("develop")
            && pr.merge_commit_sha().map(CommitSha::as_str) == Some(merge_sha)));

    transport
        .responses
        .as_object_mut()
        .ok_or("responses")?
        .insert(
            endpoint.to_owned(),
            serde_json::json!({"values": [first.clone(), second]}),
        );
    let ambiguous = digest_bitbucket_with_hints(&config()?, None, &hints, at.clone(), &transport)?;
    assert_eq!(ambiguous.pull_requests().len(), 2);

    transport
        .responses
        .as_object_mut()
        .ok_or("responses")?
        .insert(
            endpoint.to_owned(),
            serde_json::json!({
                "values": [first],
                "next": "https://api.bitbucket.org/2.0/repositories/acme/service/pullrequests?page=2"
            }),
        );
    let truncated = digest_bitbucket_with_hints(&config()?, None, &hints, at, &transport)?;
    assert!(truncated.pull_requests().is_empty());
    Ok(())
}
