use super::*;

#[test]
fn partial_data_without_errors_array_omits_truncated_mismatched_and_null_prs()
-> Result<(), Box<dyn Error>> {
    let repos = vec![GithubRepo::parse("acme/service")?];
    let t1 = Timestamp::parse("2026-12-15T14:00:05Z")?;
    let t2 = Timestamp::parse("2026-12-15T14:04:05Z")?;

    let complete = parse_graphql_response(
        &two_repos()?,
        &RawGraphqlResponse {
            status_code: 200,
            body: COMPLETE_FIXTURE.to_owned(),
        },
        t1,
    )?;
    let previous = reconcile_snapshot(&DigestSnapshot::empty(), &complete).snapshot;

    let partial = parse_graphql_response(
        &repos,
        &RawGraphqlResponse {
            status_code: 200,
            body: PARTIAL_NO_ERRORS_FIXTURE.to_owned(),
        },
        t2,
    )?;

    assert!(partial.is_partial());
    assert_eq!(partial.pull_requests().len(), 1);
    assert_eq!(
        partial
            .pull_requests()
            .first()
            .ok_or("missing PR #41")?
            .number()
            .get(),
        41
    );

    let pr42_scope = PartialErrorScope::PullRequest {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/service")?,
        number: PullRequestNumber::new(42)?,
    };
    let pr43_scope = PartialErrorScope::PullRequest {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/service")?,
        number: PullRequestNumber::new(43)?,
    };
    assert!(partial.partial_errors().iter().any(|e| {
        e.scope() == &pr42_scope
            && e.code().map(agent_supervisor::state::ErrorCode::as_str)
                == Some(GRAPHQL_TRUNCATED_CODE)
    }));
    assert!(partial.partial_errors().iter().any(|e| {
        e.scope() == &pr43_scope
            && e.code().map(agent_supervisor::state::ErrorCode::as_str)
                == Some(GRAPHQL_PARTIAL_CODE)
    }));
    assert!(
        partial
            .partial_errors()
            .iter()
            .any(|e| e.scope() == &PartialErrorScope::Adapter)
    );

    let reconciled = reconcile_snapshot(&previous, &partial);
    assert!(reconciled.new_events.is_empty());
    assert!(
        reconciled
            .snapshot
            .pull_requests
            .iter()
            .any(|pr| pr.repository().as_str() == "acme/service" && pr.number().get() == 42)
    );

    Ok(())
}

#[test]
fn unlocalized_graphql_error_fails_closed_for_all_prs() -> Result<(), Box<dyn Error>> {
    let repos = vec![GithubRepo::parse("acme/service")?];
    let body = serde_json::json!({
        "data": {
            "rateLimit": {
                "cost": 10,
                "remaining": 4900,
                "limit": 5000,
                "resetAt": "2026-12-15T15:00:00Z"
            },
            "r0": {
                "nameWithOwner": "acme/service",
                "pullRequests": {
                    "pageInfo": { "hasNextPage": false },
                    "nodes": [
                        {
                            "number": 41,
                            "title": "feat: valid pr",
                            "state": "OPEN",
                            "isDraft": false,
                            "headRefOid": "1111111111111111111111111111111111111111",
                            "updatedAt": "2026-12-15T14:00:00Z",
                            "author": { "login": "alice" },
                            "commits": { "nodes": [] },
                            "reviews": { "pageInfo": { "hasNextPage": false }, "nodes": [] },
                            "comments": { "pageInfo": { "hasNextPage": false }, "nodes": [] },
                            "reviewThreads": { "pageInfo": { "hasNextPage": false }, "nodes": [] }
                        }
                    ]
                },
                "issues": { "pageInfo": { "hasNextPage": false }, "nodes": [] }
            }
        },
        "errors": [
            { "message": "Backend timeout without path" }
        ]
    })
    .to_string();

    let result = parse_graphql_response(
        &repos,
        &RawGraphqlResponse {
            status_code: 200,
            body,
        },
        Timestamp::parse("2026-12-15T14:00:05Z")?,
    )?;

    assert!(result.pull_requests().is_empty());
    assert!(result.tickets().is_empty());
    assert!(result.event_ids().is_empty());
    assert!(
        result
            .partial_errors()
            .iter()
            .any(|e| e.scope() == &PartialErrorScope::Adapter)
    );

    Ok(())
}

#[test]
fn rate_limit_below_20_percent_skips_pass_until_reset_at() -> Result<(), Box<dyn Error>> {
    let config = DigestConfig::new(two_repos()?)?;
    assert_eq!(config.min_remaining_percent, DEFAULT_MIN_REMAINING_PERCENT);
    let reset_at = Timestamp::parse("2026-12-15T15:00:00Z")?;
    let before_reset = Timestamp::parse("2026-12-15T14:50:00Z")?;
    let at_reset = Timestamp::parse("2026-12-15T15:00:00Z")?;

    let initial_complete = digest_github(
        &config,
        None,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned()),
    )?;
    let previous = reconcile_snapshot(&DigestSnapshot::empty(), &initial_complete).snapshot;

    let exactly_20_percent = ApiConsumption::new(
        ConsumptionUnit::Points,
        28,
        Some(1000),
        Some(5000),
        Some(reset_at.clone()),
    )?;
    let boundary_transport = RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned());
    let boundary_result = digest_github(
        &config,
        Some(&exactly_20_percent),
        before_reset.clone(),
        &boundary_transport,
    )?;
    assert_eq!(boundary_transport.call_count(), 1);
    assert!(!is_rate_limit_skipped(&boundary_result));

    let below_20_percent = ApiConsumption::new(
        ConsumptionUnit::Points,
        28,
        Some(999),
        Some(5000),
        Some(reset_at),
    )?;
    let skipped_transport = RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned());
    let skipped = digest_github(
        &config,
        Some(&below_20_percent),
        before_reset,
        &skipped_transport,
    )?;
    assert_eq!(skipped_transport.call_count(), 0);
    assert!(is_rate_limit_skipped(&skipped));
    assert_eq!(skipped.api_consumption().consumed(), 0);
    assert_eq!(skipped.api_consumption().remaining(), Some(999));
    assert!(skipped.pull_requests().is_empty());
    assert!(skipped.tickets().is_empty());
    assert!(skipped.partial_errors().iter().any(|e| {
        e.scope() == &PartialErrorScope::Adapter
            && e.code().map(agent_supervisor::state::ErrorCode::as_str) == Some(RATE_LIMIT_LOW_CODE)
    }));

    let reconciled_skip = reconcile_snapshot(&previous, &skipped);
    assert!(reconciled_skip.skipped);
    assert!(reconciled_skip.new_events.is_empty());
    assert_eq!(
        reconciled_skip.snapshot.pull_requests,
        previous.pull_requests
    );
    assert_eq!(reconciled_skip.snapshot.tickets, previous.tickets);

    let after_reset_transport = RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned());
    let after_reset = digest_github(
        &config,
        Some(&below_20_percent),
        at_reset,
        &after_reset_transport,
    )?;
    assert_eq!(after_reset_transport.call_count(), 1);
    assert!(!is_rate_limit_skipped(&after_reset));

    Ok(())
}

#[test]
fn transport_and_protocol_failures_fail_closed() -> Result<(), Box<dyn Error>> {
    let repos = vec![GithubRepo::parse("acme/service")?];
    let now = Timestamp::parse("2026-12-15T14:00:05Z")?;

    assert!(matches!(
        parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 502,
                body: "Bad Gateway".to_owned(),
            },
            now.clone(),
        ),
        Err(DigestError::HttpStatus { status: 502, .. })
    ));

    assert!(matches!(
        parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: "{not json".to_owned(),
            },
            now.clone(),
        ),
        Err(DigestError::InvalidJson { .. })
    ));

    assert!(matches!(
        parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: r#"{"errors":[{"message":"Bad credentials"}]}"#.to_owned(),
            },
            now.clone(),
        ),
        Err(DigestError::GraphqlFailure { .. })
    ));

    assert!(matches!(
        parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: r#"{"data":{"rateLimit":null,"r0":null}}"#.to_owned(),
            },
            now,
        ),
        Err(DigestError::MissingRateLimit)
    ));

    let http_200 = "HTTP/2.0 200 OK\nContent-Type: application/json\r\n\r\n{\"data\":{}}";
    let parsed = parse_http_response(http_200)?;
    assert_eq!(parsed.status_code, 200);
    assert_eq!(parsed.body, "{\"data\":{}}");

    let http_100_then_200 =
        "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{}";
    let parsed_100 = parse_http_response(http_100_then_200)?;
    assert_eq!(parsed_100.status_code, 200);
    assert_eq!(parsed_100.body, "{}");

    assert!(matches!(
        parse_http_response("not an http response"),
        Err(DigestError::MalformedHttpResponse { .. })
    ));

    Ok(())
}

#[test]
fn clock_formats_unix_timestamps_accurately_including_leap_years() -> Result<(), Box<dyn Error>> {
    assert_eq!(
        timestamp_from_unix_secs(0)?.as_str(),
        "1970-01-01T00:00:00Z"
    );
    assert_eq!(
        timestamp_from_unix_secs(1_709_251_199)?.as_str(),
        "2024-02-29T23:59:59Z"
    );
    assert_eq!(
        timestamp_from_unix_secs(1_797_343_200)?.as_str(),
        "2026-12-15T14:00:00Z"
    );
    assert_eq!(
        timestamp_from_unix_secs(4_107_542_400)?.as_str(),
        "2100-03-01T00:00:00Z"
    );
    Ok(())
}
