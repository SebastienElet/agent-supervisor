use super::*;
use agent_supervisor_collect::github::{DigestSnapshot, is_rate_limit_skipped, reconcile_snapshot};
use agent_supervisor_domain::{PartialError, PartialErrorScope};
use agent_supervisor_runtime::run::DegradedScopes;

#[test]
fn repository_failures_preserve_previous_state_without_suspending_healthy_issues() -> TestResult {
    let previous =
        Recording::new([page(0, true)?, page(1, true)?, page(2, true)?]).collect(3, true)?;
    let snapshot = reconcile_snapshot(&DigestSnapshot::empty(), &previous).snapshot;
    for failure in ["timeout", "unlocalized", "null", "identity", "repository"] {
        let mut failed = page(1, true)?;
        match failure {
            "identity" => set(
                &mut failed,
                "/data/r0/nameWithOwner",
                json!("example/repo-0"),
            )?,
            "null" => set(&mut failed, "/data/r0", Value::Null)?,
            "timeout" => {}
            _ => {
                let path = if failure == "repository" {
                    json!(["r0"])
                } else {
                    Value::Null
                };
                failed.as_object_mut().ok_or("response")?.insert(
                    "errors".into(),
                    json!([{"path":path,"message":"not available"}]),
                );
            }
        }
        let recording = Recording::new([page(0, true)?, failed, page(2, true)?]);
        if failure == "timeout" {
            *recording
                .responses
                .borrow_mut()
                .get_mut(1)
                .ok_or("response")? = Err(DigestError::Timeout { timeout_secs: 20 });
        }
        let result = recording.collect(3, true)?;
        assert_eq!(result.pull_requests().len(), 2);
        assert_eq!(result.tickets().len(), 2);
        assert_eq!(
            result.api_consumption().consumed(),
            if failure == "timeout" { 4 } else { 6 }
        );
        assert!(
            matches!(result.partial_errors().first().map(PartialError::scope),Some(PartialErrorScope::Repository{repository,..}) if repository.as_str()=="example/repo-1")
        );
        let degraded = DegradedScopes::from_adapter_result(&result);
        for ticket in previous.tickets() {
            assert_eq!(
                degraded.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket)),
                ticket.id().as_str() == "ticket-1"
            );
        }
        let recovered = reconcile_snapshot(&snapshot, &result);
        assert_eq!(recovered.snapshot.tickets.len(), 3);
        assert_eq!(recovered.snapshot.pull_requests.len(), 3);
        assert!(recovered.new_events.is_empty());
    }
    Ok(())
}

#[test]
fn absent_quota_overflow_and_total_transport_failure_fail_closed() -> TestResult {
    let mut missing = page(0, true)?;
    set(&mut missing, "/data/rateLimit", Value::Null)?;
    let recording = Recording::new([missing, page(1, true)?]);
    assert!(matches!(
        recording
            .collect(2, true)
            .err()
            .and_then(|error| error.downcast::<DigestError>().ok())
            .as_deref(),
        Some(DigestError::MissingRateLimit)
    ));
    assert_eq!(recording.requests.borrow().len(), 1);

    let mut expensive = page(0, true)?;
    set(&mut expensive, "/data/rateLimit/cost", json!(u64::MAX))?;
    let result = Recording::new([expensive, page(1, true)?]).collect(2, true);
    assert!(matches!(
        result
            .err()
            .and_then(|error| error.downcast::<DigestError>().ok())
            .as_deref(),
        Some(DigestError::MalformedHttpResponse {
            reason: "GraphQL rate-limit cost overflow"
        })
    ));

    let recording = Recording::new([]);
    for _ in 0..2 {
        recording
            .responses
            .borrow_mut()
            .push_back(Err(DigestError::Timeout { timeout_secs: 20 }));
    }
    assert!(matches!(
        recording
            .collect(2, true)
            .err()
            .and_then(|error| error.downcast::<DigestError>().ok())
            .as_deref(),
        Some(DigestError::Timeout { .. })
    ));
    Ok(())
}

#[test]
fn secondary_limit_and_exhaustion_stop_before_the_next_request() -> TestResult {
    for secondary in [false, true] {
        let mut response = page(0, true)?;
        if secondary {
            response.as_object_mut().ok_or("page")?.insert(
                "errors".into(),
                json!([{"type":"RATE_LIMITED","message":"slow down"}]),
            );
        } else {
            set(&mut response, "/data/rateLimit/remaining", json!(0))?;
        }
        let recording = Recording::new([response]);
        let result = recording.collect(3, true)?;
        assert!(is_rate_limit_skipped(&result));
        assert_eq!(result.api_consumption().consumed(), 2);
        assert_eq!(recording.requests.borrow().len(), 1);
        assert_eq!(result.tickets().len(), usize::from(!secondary));
    }
    Ok(())
}

#[test]
fn supported_inventory_boundary_and_nonterminal_last_page() -> TestResult {
    for (list, pages) in [("issues", 101), ("pullRequests", 5)] {
        for overflow in [false, true] {
            let mut responses = Vec::new();
            for index in 0..pages {
                let mut response = page(0, true)?;
                if list == "issues" {
                    set(
                        &mut response,
                        "/data/r0/issues/nodes/0/id",
                        json!(format!("ticket-{index}")),
                    )?;
                    set(
                        &mut response,
                        "/data/r0/issues/nodes/0/number",
                        json!(index + 1),
                    )?;
                } else {
                    let pr = response
                        .pointer("/data/r0/pullRequests/nodes/0")
                        .ok_or("pr")?;
                    let mut nodes = Vec::new();
                    for i in 1..=5 {
                        let mut node = pr.clone();
                        set(&mut node, "/number", json!(index * 5 + i))?;
                        nodes.push(node);
                    }
                    set(&mut response, "/data/r0/pullRequests/nodes", json!(nodes))?;
                }
                if index + 1 < pages || overflow {
                    next(&mut response, list, &json!(index.to_string()))?;
                }
                responses.push(response);
            }
            let recording = Recording::new(responses);
            let result = recording.collect(1, true)?;
            assert_eq!(result.is_partial(), overflow);
            assert_eq!(recording.requests.borrow().len(), pages);
            if list == "issues" {
                assert_eq!(result.tickets().len(), if overflow { 0 } else { 101 });
                assert_eq!(result.pull_requests().len(), 1);
            } else {
                assert_eq!(result.pull_requests().len(), if overflow { 0 } else { 25 });
                assert_eq!(result.tickets().len(), 1);
            }
        }
    }
    Ok(())
}

#[test]
fn invalid_issue_identity_defers_only_its_list() -> TestResult {
    let mut response = page(0, true)?;
    let mut invalid = response
        .pointer("/data/r0/issues/nodes/0")
        .ok_or("issue")?
        .clone();
    set(&mut invalid, "/id", json!("bad id"))?;
    set(&mut invalid, "/number", json!(123))?;
    response
        .pointer_mut("/data/r0/issues/nodes")
        .and_then(Value::as_array_mut)
        .ok_or("issues")?
        .push(invalid);
    let result = Recording::new([response, page(1, true)?]).collect(2, true)?;
    assert_eq!(result.tickets().len(), 1);
    assert_eq!(result.pull_requests().len(), 2);
    assert!(matches!(
        result.partial_errors().first().map(PartialError::scope),
        Some(PartialErrorScope::GithubIssues { .. })
    ));
    Ok(())
}

#[test]
fn retry_after_stops_this_pass_and_defers_the_next_without_sliding() -> TestResult {
    let response = agent_supervisor_collect::github::parse_http_response(
        "HTTP/2 429 Too Many Requests\r\nRetry-After: 240\r\n\r\n{}",
    );
    let recording = Recording::new([page(0, true)?]);
    recording.responses.borrow_mut().push_back(response);
    let result = recording.collect(3, true)?;
    assert_eq!(result.tickets().len(), 1);
    assert_eq!(result.api_consumption().consumed(), 2);
    assert_eq!(
        result
            .api_consumption()
            .next_poll_at()
            .map(Timestamp::as_str),
        Some("2026-12-15T14:04:00Z")
    );
    let later = Recording::new([page(0, true)?]);
    let deferred = digest_github(
        &config(1, true)?,
        Some(result.api_consumption()),
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &later,
    )?;
    assert!(later.requests.borrow().is_empty());
    assert!(is_rate_limit_skipped(&deferred));
    assert_eq!(deferred.api_consumption().consumed(), 0);
    assert_eq!(
        deferred.api_consumption().next_poll_at(),
        result.api_consumption().next_poll_at()
    );
    let resumed = digest_github(
        &config(1, true)?,
        Some(deferred.api_consumption()),
        Timestamp::parse("2026-12-15T14:04:00Z")?,
        &later,
    )?;
    assert!(!resumed.is_partial());
    Ok(())
}

#[test]
fn retry_headers_are_validated_and_partial_graphql_cost_is_not_lost() -> TestResult {
    use agent_supervisor_collect::github::parse_http_response;
    assert!(matches!(
        parse_http_response("HTTP/2 403 Forbidden\r\nRetry-After: invalid\r\n\r\n{}"),
        Err(DigestError::MalformedHttpResponse { .. })
    ));
    let raw = format!("HTTP/2 200 OK\r\nretry-after: 75\r\n\r\n{}", page(1, true)?);
    let recording = Recording::new([page(0, true)?]);
    recording
        .responses
        .borrow_mut()
        .push_back(parse_http_response(&raw));
    let result = recording.collect(3, true)?;
    assert_eq!(result.api_consumption().consumed(), 4);
    assert_eq!(result.api_consumption().remaining(), Some(3999));
    assert_eq!(
        result
            .api_consumption()
            .next_poll_at()
            .map(Timestamp::as_str),
        Some("2026-12-15T14:01:15Z")
    );
    assert_eq!(result.tickets().len(), 1);
    Ok(())
}

#[test]
fn a_malformed_issue_with_a_valid_id_does_not_hide_its_neighbors() -> TestResult {
    let mut response = page(0, true)?;
    let mut invalid = response
        .pointer("/data/r0/issues/nodes/0")
        .ok_or("issue")?
        .clone();
    set(&mut invalid, "/id", json!("invalid-issue"))?;
    set(&mut invalid, "/number", Value::Null)?;
    response
        .pointer_mut("/data/r0/issues/nodes")
        .and_then(Value::as_array_mut)
        .ok_or("issues")?
        .push(invalid);
    let result = Recording::new([response]).collect(1, true)?;
    assert_eq!(result.tickets().len(), 1);
    assert!(
        matches!(result.partial_errors().first().map(PartialError::scope),Some(PartialErrorScope::Ticket{id,..}) if id.as_str()=="invalid-issue")
    );
    Ok(())
}
