use super::*;

const SHORT_SHA: &str = "a1b2c3d4e5f6";
const FULL_SHA: &str = "a1b2c3d4e5f60123456789abcdef0123456789ab";
const COMMIT_DETAIL: &str = "/repositories/acme/service/commit/a1b2c3d4e5f6";
const SHORT_STATUSES: &str = "/repositories/acme/service/commit/a1b2c3d4e5f60123456789abcdef0123456789ab/statuses?pagelen=100";
const SHORT_PIPELINES: &str = "/repositories/acme/service/pipelines?target.commit.hash=a1b2c3d4e5f60123456789abcdef0123456789ab&pagelen=100";

fn cloud_with_abbreviated_hash() -> Result<FixtureTransport, Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let responses = transport
        .responses
        .as_object_mut()
        .ok_or("responses object")?;
    *responses
        .get_mut(PRS)
        .and_then(|page| page.pointer_mut("/values/0/source/commit/hash"))
        .ok_or("PR source.commit.hash")? = SHORT_SHA.into();
    responses.insert(
        COMMIT_DETAIL.to_owned(),
        serde_json::json!({
            "type": "commit",
            "hash": FULL_SHA
        }),
    );
    let statuses = responses.remove(STATUSES).ok_or("statuses fixture")?;
    responses.insert(SHORT_STATUSES.to_owned(), statuses);
    let mut pipelines = responses.remove(PIPELINES).ok_or("pipelines fixture")?;
    *pipelines
        .pointer_mut("/values/0/target/commit/hash")
        .ok_or("pipeline target commit hash")? = FULL_SHA.into();
    responses.insert(SHORT_PIPELINES.to_owned(), pipelines);
    Ok(transport)
}

#[test]
fn cloud_abbreviated_pr_hash_resolves_full_sha_for_statuses_and_pipelines()
-> Result<(), Box<dyn Error>> {
    let transport = cloud_with_abbreviated_hash()?;
    let result = collect(&transport)?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    assert_eq!(result.pull_requests().len(), 1);
    let pr = result.pull_requests().first().ok_or("missing PR")?;
    assert_eq!(pr.head_sha().as_str(), FULL_SHA);
    assert_eq!(result.api_consumption().consumed(), 7);
    assert_eq!(
        *transport.calls.borrow(),
        [
            PRS,
            COMMIT_DETAIL,
            SHORT_STATUSES,
            SHORT_PIPELINES,
            COMMENTS,
            TASKS,
            STEPS,
        ]
    );
    assert!(events(&result).contains(
        &"bitbucket:acme/service#42:ci=pipeline/%7B11111111-2222-3333-4444-555555555555%7D/2026-12-16T11%3A01%3A00Z:attempt=1:success".to_owned()
    ));
    assert!(events(&result).contains(
        &"bitbucket:acme/service#42:ci=status/tests%3Aunit/SUCCESSFUL/2026-12-16T11%3A01%3A00Z:attempt=1:success".to_owned()
    ));
    Ok(())
}

#[test]
fn cloud_abbreviated_pr_hash_failure_paths_fail_closed_within_pr_scope()
-> Result<(), Box<dyn Error>> {
    let good = collect(&cloud_with_abbreviated_hash()?)?;

    for invalid_commit_response in [
        serde_json::json!({}),
        serde_json::json!({ "hash": null }),
        serde_json::json!({ "hash": "" }),
        serde_json::json!({ "hash": SHORT_SHA }),
        serde_json::json!({ "hash": "A1B2C3D4E5F60123456789ABCDEF0123456789AB" }),
        serde_json::json!({ "hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" }),
    ] {
        let mut transport = cloud_with_abbreviated_hash()?;
        *transport.response_mut(COMMIT_DETAIL)? = invalid_commit_response.clone();
        let result = collect(&transport)?;
        assert!(
            result.pull_requests().is_empty(),
            "{invalid_commit_response}"
        );
        assert!(result.event_ids().is_empty(), "{invalid_commit_response}");
        assert!(matches!(
            result
                .partial_errors()
                .first()
                .map(agent_supervisor_domain::PartialError::scope),
            Some(PartialErrorScope::PullRequest { number, .. }) if number.get() == 42
        ));
        assert_eq!(
            transport.calls.borrow().as_slice(),
            &[PRS, COMMIT_DETAIL],
            "{invalid_commit_response}"
        );
        let reconciled = reconcile_snapshot(&snapshot(&good), &result);
        assert!(reconciled.new_events.is_empty());
        assert_eq!(reconciled.snapshot.pull_requests, good.pull_requests());
    }

    let mut missing_commit = cloud_with_abbreviated_hash()?;
    missing_commit
        .responses
        .as_object_mut()
        .ok_or("responses")?
        .remove(COMMIT_DETAIL);
    let missing_result = collect(&missing_commit)?;
    assert!(missing_result.is_partial());
    assert!(missing_result.pull_requests().is_empty());
    assert_eq!(missing_result.api_consumption().consumed(), 2);
    assert_eq!(
        missing_commit.calls.borrow().as_slice(),
        &[PRS, COMMIT_DETAIL]
    );
    Ok(())
}

#[test]
fn cloud_abbreviated_pr_hash_respects_budget_and_skips_lookup_for_malformed_prs()
-> Result<(), Box<dyn Error>> {
    let transport = cloud_with_abbreviated_hash()?;
    let tight_config = config()?.with_polling(600, 1000, 1)?;
    let budget_result = digest_bitbucket(
        &tight_config,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert!(budget_result.is_partial());
    assert!(budget_result.pull_requests().is_empty());
    assert_eq!(budget_result.api_consumption().consumed(), 1);
    assert_eq!(transport.calls.borrow().as_slice(), &[PRS]);
    assert!(budget_result.partial_errors().first().is_some_and(|error| {
        error
            .message()
            .as_str()
            .contains("request budget exhausted")
    }));

    for bad_hash in [
        "123456",
        "A1B2C3D4E5F6",
        "not-a-hex-sha",
        "../other/path",
        "a1b2c3d4e5f6?x=1",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ] {
        let mut transport = cloud_with_abbreviated_hash()?;
        *transport
            .first_mut(PRS)?
            .pointer_mut("/source/commit/hash")
            .ok_or("hash")? = bad_hash.into();
        let result = collect(&transport)?;
        assert!(result.is_partial(), "bad_hash={bad_hash}");
        assert!(result.pull_requests().is_empty(), "bad_hash={bad_hash}");
        assert_eq!(
            transport.calls.borrow().as_slice(),
            &[PRS],
            "unexpected commit lookup for bad_hash={bad_hash}"
        );
    }

    let mut invalid_title = cloud_with_abbreviated_hash()?;
    *invalid_title
        .first_mut(PRS)?
        .get_mut("title")
        .ok_or("title")? = serde_json::Value::Null;
    let invalid_title_result = collect(&invalid_title)?;
    assert!(invalid_title_result.is_partial());
    assert_eq!(invalid_title.calls.borrow().as_slice(), &[PRS]);

    let mut mixed = cloud_with_abbreviated_hash()?;
    let mut failing_pr = mixed.first_mut(PRS)?.clone();
    *failing_pr.get_mut("id").ok_or("id")? = 43.into();
    *failing_pr
        .pointer_mut("/source/commit/hash")
        .ok_or("hash")? = "deadbeef1234".into();
    mixed
        .response_mut(PRS)?
        .get_mut("values")
        .ok_or("values")?
        .as_array_mut()
        .ok_or("PR list")?
        .push(failing_pr);
    let mixed_result = collect(&mixed)?;
    assert_eq!(mixed_result.pull_requests().len(), 1);
    assert_eq!(
        mixed_result
            .pull_requests()
            .first()
            .map(|pr| pr.head_sha().as_str()),
        Some(FULL_SHA)
    );
    assert_eq!(mixed_result.partial_errors().len(), 1);
    assert!(matches!(
        mixed_result
            .partial_errors()
            .first()
            .map(agent_supervisor_domain::PartialError::scope),
        Some(PartialErrorScope::PullRequest { number, .. }) if number.get() == 43
    ));
    Ok(())
}

#[test]
fn data_center_rejects_abbreviated_pr_hash_without_commit_lookup() -> Result<(), Box<dyn Error>> {
    let mut responses: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/bitbucket_data_center.json"
    ))?;
    let dc_prs = "/rest/api/1.0/projects/ACME/repos/service/pull-requests?state=OPEN&limit=100";
    *responses
        .get_mut(dc_prs)
        .and_then(|page| page.pointer_mut("/values/0/fromRef/latestCommit"))
        .ok_or("latestCommit")? = SHORT_SHA.into();
    let transport = FixtureTransport {
        responses,
        calls: RefCell::new(Vec::new()),
    };
    let dc_config = BitbucketConfig::new(
        vec![RepositoryId::parse("ACME/service")?],
        BitbucketEdition::DataCenter,
    )?;
    let result = digest_bitbucket(
        &dc_config,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert!(result.is_partial());
    assert!(result.pull_requests().is_empty());
    assert_eq!(transport.calls.borrow().as_slice(), &[dc_prs]);
    Ok(())
}
