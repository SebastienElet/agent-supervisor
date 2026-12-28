use super::*;

#[test]
fn one_filtered_query_records_requests_and_complexity() -> Result<(), Box<dyn Error>> {
    let transport = RecordingTransport::complete();
    let config = LinearConfig::new("ENG".to_owned())?;
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:01:00Z")?,
        &transport,
    )?;
    assert_eq!(transport.calls.borrow().len(), 1);
    let calls = transport.calls.borrow();
    let request = calls.first().ok_or("request")?;
    assert!(request.query.contains("orderBy: updatedAt"));
    assert_eq!(
        request.variables.pointer("/filter/team/key/eq"),
        Some(&serde_json::json!("ENG"))
    );
    assert_eq!(pass.result.api_consumption().consumed(), 1);
    assert_eq!(pass.result.api_consumption().remaining(), Some(2499));
    assert_eq!(
        pass.complexity
            .as_ref()
            .map(agent_supervisor_domain::ApiConsumption::consumed),
        Some(850)
    );
    Ok(())
}

#[test]
fn malformed_and_incomplete_tickets_retain_previous_state() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_collect::github::{DigestSnapshot, reconcile_snapshot};
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let previous = parse_response(COMPLETE, now.clone())?;
    let snapshot = DigestSnapshot {
        tickets: previous.tickets().to_vec(),
        ..DigestSnapshot::empty()
    };
    for (path, replacement) in [
        (
            "/data/issues/nodes/0/comments/pageInfo/hasNextPage",
            serde_json::json!(true),
        ),
        (
            "/data/issues/nodes/0/labels/pageInfo/hasNextPage",
            serde_json::json!(true),
        ),
        (
            "/data/issues/nodes/0/comments/nodes/0/user",
            serde_json::Value::Null,
        ),
        (
            "/data/issues/nodes/0/state/type",
            serde_json::json!("future-state"),
        ),
        (
            "/data/issues/nodes/0/updatedAt",
            serde_json::json!("yesterday"),
        ),
        (
            "/data/issues/nodes/0/identifier",
            serde_json::json!("ENG 42"),
        ),
        (
            "/data/issues/nodes/0/labels/nodes",
            serde_json::json!([{"name":"coord:DOT"},{"name":"coord:supervisor"}]),
        ),
        (
            "/data/issues/nodes/0/labels/nodes/0/name",
            serde_json::json!("coord:"),
        ),
        ("/data/issues/pageInfo/hasNextPage", serde_json::json!(true)),
        ("/data/issues/nodes/0", serde_json::Value::Null),
    ] {
        let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
        *body.pointer_mut(path).ok_or("fixture path")? = replacement;
        let result = parse_response(&body.to_string(), now.clone())?;
        assert!(result.is_partial(), "{path}");
        assert!(result.tickets().is_empty(), "{path}");
        let delta = reconcile_snapshot(&snapshot, &result);
        assert!(delta.new_events.is_empty(), "{path}");
        assert_eq!(delta.snapshot.tickets, snapshot.tickets, "{path}");
    }
    let partial = parse_response(
        include_str!("../../../../../tests/fixtures/linear/partial_errors.json"),
        now,
    )?;
    assert!(partial.is_partial());
    assert!(partial.event_ids().is_empty());
    assert!(
        reconcile_snapshot(&snapshot, &partial)
            .new_events
            .is_empty()
    );
    Ok(())
}

#[test]
fn empty_response_and_invalid_protocol_are_distinct() -> Result<(), Box<dyn Error>> {
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let result = parse_response(
        r#"{"data":{"issues":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}"#,
        now.clone(),
    )?;
    assert!(!result.is_partial());
    assert!(result.tickets().is_empty());
    for body in [
        "",
        "not json",
        "null",
        "{}",
        r#"{"data":null}"#,
        r#"{"errors":null}"#,
        r#"{"data":{"issues":{"nodes":[]}}}"#,
    ] {
        assert!(parse_response(body, now.clone()).is_err(), "{body}");
    }
    Ok(())
}

#[test]
fn duplicate_ids_are_rejected_and_states_are_explicit() -> Result<(), Box<dyn Error>> {
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    for (raw, expected) in [
        ("triage", "triage"),
        ("backlog", "backlog"),
        ("unstarted", "todo"),
        ("started", "in_progress"),
        ("completed", "done"),
        ("canceled", "canceled"),
        ("duplicate", "canceled"),
    ] {
        let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
        *body
            .pointer_mut("/data/issues/nodes/0/state/type")
            .ok_or("state")? = serde_json::json!(raw);
        let result = parse_response(&body.to_string(), now.clone())?;
        assert_eq!(
            result.tickets().first().ok_or("ticket")?.state().as_str(),
            expected
        );
    }
    let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
    let comment = body
        .pointer("/data/issues/nodes/0/comments/nodes/0")
        .ok_or("comment")?
        .clone();
    body.pointer_mut("/data/issues/nodes/0/comments/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("comments")?
        .push(comment);
    assert!(parse_response(&body.to_string(), now.clone())?.is_partial());
    let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
    let ticket = body
        .pointer("/data/issues/nodes/0")
        .ok_or("ticket")?
        .clone();
    body.pointer_mut("/data/issues/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("tickets")?
        .push(ticket);
    assert!(parse_response(&body.to_string(), now).is_err());
    Ok(())
}

#[test]
fn edits_and_reordering_do_not_create_comment_events() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_collect::github::{DigestSnapshot, reconcile_snapshot};
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let previous = parse_response(COMPLETE, now.clone())?;
    let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
    *body
        .pointer_mut("/data/issues/nodes/0/comments/nodes/0/updatedAt")
        .ok_or("updatedAt")? = serde_json::json!("2026-12-01T09:30:00Z");
    let current = parse_response(&body.to_string(), now)?;
    let snapshot = DigestSnapshot {
        tickets: previous.tickets().to_vec(),
        ..DigestSnapshot::empty()
    };
    assert!(
        reconcile_snapshot(&snapshot, &current)
            .new_events
            .is_empty()
    );
    let event = "linear:b6bfed59-57c4-458d-b954-5326e41066f2:comment=new-comment";
    let parsed: agent_supervisor_domain::EventId = event.parse()?;
    assert_eq!(parsed.to_string(), event);
    for invalid in [
        "linear:id:comment=",
        "linear:id:comment=x:extra",
        "linear::comment=x",
    ] {
        assert!(invalid.parse::<agent_supervisor_domain::EventId>().is_err());
    }
    Ok(())
}

#[test]
fn polling_and_all_observed_budgets_are_honored() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?;
    let start = Timestamp::parse("2026-12-01T10:00:00Z")?;
    let transport = RecordingTransport::complete();
    let previous = digest_linear(&config, None, start, &transport)?;
    let skipped = digest_linear(
        &config,
        Some(&previous),
        Timestamp::parse("2026-12-01T10:01:59Z")?,
        &transport,
    )?;
    assert_eq!(transport.calls.borrow().len(), 1);
    assert_eq!(skipped.result.api_consumption().consumed(), 0);
    let skipped: agent_supervisor_collect::linear::LinearPass =
        serde_json::from_str(&serde_json::to_string(&skipped)?)?;
    let _ = digest_linear(
        &config,
        Some(&skipped),
        Timestamp::parse("2026-12-01T10:02:00Z")?,
        &transport,
    )?;
    assert_eq!(transport.calls.borrow().len(), 2);
    for (name, value) in [
        ("X-RateLimit-Requests-Remaining", "499"),
        ("X-RateLimit-Complexity-Remaining", "1"),
        ("X-RateLimit-Endpoint-Requests-Remaining", "0"),
    ] {
        let mut limited = RecordingTransport::complete();
        limited.response.headers.insert(
            "X-RateLimit-Endpoint-Requests-Limit".to_owned(),
            "100".to_owned(),
        );
        limited
            .response
            .headers
            .insert(name.to_owned(), value.to_owned());
        let previous = digest_linear(
            &config,
            None,
            Timestamp::parse("2026-12-01T10:00:00Z")?,
            &limited,
        )?;
        assert!(
            agent_supervisor_collect::github::is_rate_limit_skipped(&previous.result),
            "{name}"
        );
        let skipped = digest_linear(
            &config,
            Some(&previous),
            Timestamp::parse("2026-12-01T10:10:00Z")?,
            &limited,
        )?;
        assert_eq!(limited.calls.borrow().len(), 1, "{name}");
        assert!(skipped.result.event_ids().is_empty());
    }
    Ok(())
}

#[test]
fn retry_after_and_epoch_millisecond_reset_are_respected() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?;
    let mut transport = RecordingTransport::complete();
    transport.response.status_code = 429;
    transport.response.body =
        include_str!("../../../../../tests/fixtures/linear/rate_limited.json").to_owned();
    transport
        .response
        .headers
        .insert("Retry-After".to_owned(), "900".to_owned());
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
        &transport,
    )?;
    assert_eq!(
        pass.result
            .api_consumption()
            .next_poll_at()
            .map(Timestamp::as_str),
        Some("2026-12-01T10:15:00Z")
    );
    let _ = digest_linear(
        &config,
        Some(&pass),
        Timestamp::parse("2026-12-01T10:14:59Z")?,
        &transport,
    )?;
    assert_eq!(transport.calls.borrow().len(), 1);
    transport.response.status_code = 200;
    transport.response.body = COMPLETE.to_owned();
    let resumed = digest_linear(
        &config,
        Some(&pass),
        Timestamp::parse("2026-12-01T10:15:00Z")?,
        &transport,
    )?;
    assert!(!resumed.result.is_partial());
    assert_eq!(transport.calls.borrow().len(), 2);
    transport.response.headers.insert(
        "X-RateLimit-Requests-Reset".to_owned(),
        "1796119800001".to_owned(),
    );
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
        &transport,
    )?;
    assert_eq!(
        pass.result
            .api_consumption()
            .reset_at()
            .map(Timestamp::as_str),
        Some("2026-12-01T10:10:01Z")
    );
    Ok(())
}

#[test]
fn missing_complexity_is_unknown_and_invalid_headers_are_errors() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?;
    let now = Timestamp::parse("2026-12-01T10:00:00Z")?;
    let mut transport = RecordingTransport::complete();
    transport.response.headers.clear();
    let pass = digest_linear(&config, None, now.clone(), &transport)?;
    assert!(pass.complexity.is_none());
    assert_eq!(pass.result.api_consumption().remaining(), None);
    for (header, value) in [
        ("X-Complexity", "nan"),
        ("Retry-After", "-1"),
        ("X-RateLimit-Requests-Limit", "0"),
        ("X-RateLimit-Requests-Remaining", "2501"),
    ] {
        let mut broken = RecordingTransport::complete();
        broken
            .response
            .headers
            .insert(header.to_owned(), value.to_owned());
        assert!(digest_linear(&config, None, now.clone(), &broken).is_err());
    }
    transport.response.status_code = 401;
    assert!(digest_linear(&config, None, now, &transport).is_err());
    Ok(())
}

struct SequenceTransport {
    calls: RefCell<Vec<LinearRequest>>,
    responses: RefCell<std::collections::VecDeque<Result<LinearResponse, LinearError>>>,
}

impl SequenceTransport {
    fn new(responses: impl IntoIterator<Item = Result<LinearResponse, LinearError>>) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            responses: RefCell::new(responses.into_iter().collect()),
        }
    }
}

impl LinearTransport for SequenceTransport {
    fn execute(&self, request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        self.calls.borrow_mut().push(request.clone());
        self.responses
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| LinearError::new("unexpected extra Linear request"))?
    }
}

fn issue_node(id: &str, key: &str, state_type: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "identifier": key,
        "title": format!("Work on {key}"),
        "state": { "type": state_type },
        "updatedAt": "2026-12-01T10:00:00.000Z",
        "labels": {
            "nodes": [{ "name": "coord:supervisor" }],
            "pageInfo": { "hasNextPage": false }
        },
        "comments": {
            "nodes": [],
            "pageInfo": { "hasNextPage": false }
        }
    })
}

fn page_response(
    nodes: &[serde_json::Value],
    has_next_page: bool,
    end_cursor: Option<&str>,
    remaining: u64,
    complexity: u64,
) -> LinearResponse {
    let page_info = end_cursor.map_or_else(
        || {
            serde_json::json!({
                "hasNextPage": has_next_page
            })
        },
        |cursor| {
            serde_json::json!({
                "hasNextPage": has_next_page,
                "endCursor": cursor
            })
        },
    );
    LinearResponse {
        status_code: 200,
        body: serde_json::json!({
            "data": {
                "issues": {
                    "nodes": nodes,
                    "pageInfo": page_info
                }
            }
        })
        .to_string(),
        headers: BTreeMap::from([
            ("X-Complexity".to_owned(), complexity.to_string()),
            ("X-RateLimit-Requests-Limit".to_owned(), "2500".to_owned()),
            (
                "X-RateLimit-Requests-Remaining".to_owned(),
                remaining.to_string(),
            ),
            (
                "X-RateLimit-Complexity-Limit".to_owned(),
                "3000000".to_owned(),
            ),
            (
                "X-RateLimit-Complexity-Remaining".to_owned(),
                "2990000".to_owned(),
            ),
        ]),
    }
}

#[test]
fn query_excludes_terminal_states_and_requests_pagination_cursor() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?
        .with_assignee_id("c3201086-0134-4a90-b2d0-224aff570759".to_owned())?;
    let request = config.request();
    assert_eq!(
        request.variables.pointer("/filter/state/type/nin"),
        Some(&serde_json::json!(["completed", "canceled"]))
    );
    assert_eq!(
        request.variables.pointer("/filter/team/key/eq"),
        Some(&serde_json::json!("ENG"))
    );
    assert_eq!(
        request.variables.pointer("/filter/assignee/id/eq"),
        Some(&serde_json::json!("c3201086-0134-4a90-b2d0-224aff570759"))
    );
    assert!(request.variables.get("after").is_none());
    assert!(request.query.contains("$after: String"));
    assert!(request.query.contains("after: $after"));
    assert!(request.query.contains("endCursor"));
    graphql_parser::query::parse_query::<&str>(&request.query)?;
    Ok(())
}

#[test]
fn digest_paginates_beyond_20_active_issues_and_aggregates_budgets() -> Result<(), Box<dyn Error>> {
    let page1_nodes: Vec<_> = (1..=25)
        .map(|index| issue_node(&format!("id-{index}"), &format!("ENG-{index}"), "started"))
        .collect();
    let page2_nodes = vec![
        issue_node("id-26", "ENG-26", "unstarted"),
        issue_node("id-27", "ENG-27", "backlog"),
    ];
    let transport = SequenceTransport::new([
        Ok(page_response(
            &page1_nodes,
            true,
            Some("cursor-1"),
            2499,
            850,
        )),
        Ok(page_response(
            &page2_nodes,
            false,
            Some("cursor-2"),
            2498,
            700,
        )),
    ]);
    let config = LinearConfig::new("ENG".to_owned())?;
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:01:00Z")?,
        &transport,
    )?;
    assert!(!pass.result.is_partial());
    assert_eq!(pass.result.tickets().len(), 27);
    assert_eq!(pass.result.api_consumption().consumed(), 2);
    assert_eq!(pass.result.api_consumption().remaining(), Some(2498));
    assert_eq!(
        pass.complexity
            .as_ref()
            .map(agent_supervisor_domain::ApiConsumption::consumed),
        Some(1550)
    );
    let calls = transport.calls.borrow();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .first()
            .ok_or("page 1")?
            .variables
            .get("after")
            .is_none()
    );
    assert_eq!(
        calls.get(1).ok_or("page 2")?.variables.get("after"),
        Some(&serde_json::json!("cursor-1"))
    );
    Ok(())
}

#[test]
fn pagination_stops_on_missing_repeated_or_duplicate_cursors() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?;
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;

    for cursor in [None, Some(""), Some("   ")] {
        let missing_cursor = SequenceTransport::new([Ok(page_response(
            &[issue_node("id-1", "ENG-1", "started")],
            true,
            cursor,
            2499,
            850,
        ))]);
        let pass = digest_linear(&config, None, now.clone(), &missing_cursor)?;
        assert!(pass.result.is_partial());
        assert!(pass.result.tickets().is_empty());
        assert_eq!(
            pass.result
                .partial_errors()
                .first()
                .and_then(|err| err.code().map(agent_supervisor_domain::ErrorCode::as_str)),
            Some("graphql_truncated")
        );
        assert_eq!(missing_cursor.calls.borrow().len(), 1);
    }

    let repeated_cursor = SequenceTransport::new([
        Ok(page_response(
            &[issue_node("id-1", "ENG-1", "started")],
            true,
            Some("cursor-loop"),
            2499,
            850,
        )),
        Ok(page_response(
            &[issue_node("id-2", "ENG-2", "started")],
            true,
            Some("cursor-loop"),
            2498,
            850,
        )),
    ]);
    let pass = digest_linear(&config, None, now.clone(), &repeated_cursor)?;
    assert!(pass.result.is_partial());
    assert!(pass.result.tickets().is_empty());
    assert_eq!(pass.result.api_consumption().consumed(), 2);
    assert_eq!(
        pass.result
            .partial_errors()
            .first()
            .and_then(|err| err.code().map(agent_supervisor_domain::ErrorCode::as_str)),
        Some("graphql_truncated")
    );

    let duplicate_across_pages = SequenceTransport::new([
        Ok(page_response(
            &[issue_node("id-1", "ENG-1", "started")],
            true,
            Some("cursor-1"),
            2499,
            850,
        )),
        Ok(page_response(
            &[issue_node("id-1", "ENG-1", "started")],
            false,
            None,
            2498,
            850,
        )),
    ]);
    let pass = digest_linear(&config, None, now.clone(), &duplicate_across_pages)?;
    assert!(pass.result.is_partial());
    assert!(pass.result.tickets().is_empty());
    assert_eq!(
        pass.result
            .partial_errors()
            .first()
            .and_then(|err| err.code().map(agent_supervisor_domain::ErrorCode::as_str)),
        Some("graphql_truncated")
    );

    let duplicate_within_page = SequenceTransport::new([Ok(page_response(
        &[
            issue_node("id-1", "ENG-1", "started"),
            issue_node("id-1", "ENG-1", "started"),
        ],
        true,
        Some("cursor-1"),
        2499,
        850,
    ))]);
    assert!(digest_linear(&config, None, now, &duplicate_within_page).is_err());
    assert_eq!(duplicate_within_page.calls.borrow().len(), 1);
    Ok(())
}

#[test]
fn pagination_stops_on_rate_limits_graphql_errors_and_transport_errors()
-> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?;
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;

    let low_budget_page1 = SequenceTransport::new([Ok(page_response(
        &[issue_node("id-1", "ENG-1", "started")],
        true,
        Some("cursor-1"),
        499,
        850,
    ))]);
    let pass = digest_linear(&config, None, now.clone(), &low_budget_page1)?;
    assert!(agent_supervisor_collect::github::is_rate_limit_skipped(
        &pass.result
    ));
    assert!(pass.result.tickets().is_empty());
    assert_eq!(low_budget_page1.calls.borrow().len(), 1);

    let page2_rate_limited = SequenceTransport::new([
        Ok(page_response(
            &[issue_node("id-1", "ENG-1", "started")],
            true,
            Some("cursor-1"),
            2499,
            850,
        )),
        Ok(LinearResponse {
            status_code: 429,
            headers: BTreeMap::from([("Retry-After".to_owned(), "600".to_owned())]),
            body: include_str!("../../../../../tests/fixtures/linear/rate_limited.json").to_owned(),
        }),
    ]);
    let pass = digest_linear(&config, None, now.clone(), &page2_rate_limited)?;
    assert!(agent_supervisor_collect::github::is_rate_limit_skipped(
        &pass.result
    ));
    assert!(pass.result.tickets().is_empty());
    assert_eq!(pass.result.api_consumption().consumed(), 2);
    assert_eq!(
        pass.result
            .api_consumption()
            .next_poll_at()
            .map(Timestamp::as_str),
        Some("2026-12-01T10:11:00Z")
    );

    let page2_gql_error = SequenceTransport::new([
        Ok(page_response(
            &[issue_node("id-1", "ENG-1", "started")],
            true,
            Some("cursor-1"),
            2499,
            850,
        )),
        Ok(LinearResponse {
            status_code: 200,
            headers: BTreeMap::new(),
            body: include_str!("../../../../../tests/fixtures/linear/partial_errors.json")
                .to_owned(),
        }),
    ]);
    let pass = digest_linear(&config, None, now.clone(), &page2_gql_error)?;
    assert!(pass.result.is_partial());
    assert!(pass.result.tickets().is_empty());
    assert_eq!(pass.result.api_consumption().consumed(), 2);
    assert_eq!(
        pass.result
            .partial_errors()
            .first()
            .and_then(|err| err.code().map(agent_supervisor_domain::ErrorCode::as_str)),
        Some("graphql_partial")
    );

    let page2_transport_err = SequenceTransport::new([
        Ok(page_response(
            &[issue_node("id-1", "ENG-1", "started")],
            true,
            Some("cursor-1"),
            2499,
            850,
        )),
        Err(LinearError::new("network timeout")),
    ]);
    assert!(digest_linear(&config, None, now, &page2_transport_err).is_err());
    Ok(())
}

#[test]
fn pagination_preserves_ticket_scoped_errors_across_pages() -> Result<(), Box<dyn Error>> {
    let mut bad_issue = issue_node("id-bad", "ENG-1", "started");
    *bad_issue
        .pointer_mut("/comments/pageInfo/hasNextPage")
        .ok_or("comments hasNextPage")? = serde_json::json!(true);
    let transport = SequenceTransport::new([
        Ok(page_response(
            &[bad_issue, issue_node("id-1", "ENG-2", "started")],
            true,
            Some("cursor-1"),
            2499,
            850,
        )),
        Ok(page_response(
            &[issue_node("id-2", "ENG-3", "unstarted")],
            false,
            None,
            2498,
            700,
        )),
    ]);
    let config = LinearConfig::new("ENG".to_owned())?;
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:01:00Z")?,
        &transport,
    )?;
    assert!(pass.result.is_partial());
    assert_eq!(pass.result.tickets().len(), 2);
    assert_eq!(pass.result.partial_errors().len(), 1);
    assert_eq!(pass.result.api_consumption().consumed(), 2);
    Ok(())
}

#[test]
fn pagination_stops_at_documented_page_cap() -> Result<(), Box<dyn Error>> {
    let cap = agent_supervisor_collect::linear::MAX_ISSUE_PAGES;
    let responses = (0..cap).map(|page| {
        Ok(page_response(
            &[issue_node(
                &format!("id-{page}"),
                &format!("ENG-{}", page + 1),
                "started",
            )],
            true,
            Some(&format!("cursor-{page}")),
            2499 - page as u64,
            100,
        ))
    });
    let transport = SequenceTransport::new(responses);
    let config = LinearConfig::new("ENG".to_owned())?;
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:01:00Z")?,
        &transport,
    )?;
    assert!(pass.result.is_partial());
    assert!(pass.result.tickets().is_empty());
    assert_eq!(transport.calls.borrow().len(), cap);
    assert_eq!(pass.result.api_consumption().consumed(), cap as u64);
    assert_eq!(
        pass.result
            .partial_errors()
            .first()
            .and_then(|err| err.code().map(agent_supervisor_domain::ErrorCode::as_str)),
        Some("graphql_truncated")
    );
    Ok(())
}

#[test]
fn clamps_comment_updated_at_to_created_at_when_api_returns_earlier_timestamp()
-> Result<(), Box<dyn Error>> {
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let mut skewed = issue_node("id-skewed", "ENG-221", "started");
    *skewed
        .pointer_mut("/comments/nodes")
        .ok_or("comments nodes")? = serde_json::json!([
        {
            "id": "comment-skewed",
            "user": { "id": "user-1" },
            "createdAt": "2026-12-01T09:00:00.000Z",
            "updatedAt": "2026-12-01T08:59:59.999Z"
        },
        {
            "id": "comment-same-instant",
            "user": { "id": "user-1" },
            "createdAt": "2026-12-01T09:00:00.000Z",
            "updatedAt": "2026-12-01T09:00:00Z"
        },
        {
            "id": "comment-later",
            "user": { "id": "user-1" },
            "createdAt": "2026-12-01T09:00:00.000Z",
            "updatedAt": "2026-12-01T09:05:00.000Z"
        }
    ]);
    let response = page_response(&[skewed], false, None, 2499, 850);
    let parsed = parse_response(&response.body, now.clone())?;
    assert!(
        parsed.partial_errors().is_empty(),
        "unexpected partial errors: {:?}",
        parsed.partial_errors()
    );
    assert!(!parsed.is_partial());
    assert_eq!(parsed.tickets().len(), 1);

    let config = LinearConfig::new("ENG".to_owned())?;
    let transport = SequenceTransport::new([Ok(response)]);
    let pass = digest_linear(&config, None, now, &transport)?;
    assert!(
        pass.result.partial_errors().is_empty(),
        "unexpected partial errors: {:?}",
        pass.result.partial_errors()
    );
    assert!(!pass.result.is_partial());
    assert_eq!(pass.result.tickets().len(), 1);

    let comments = pass.result.tickets().first().ok_or("ticket")?.comments();
    assert_eq!(comments.len(), 3);

    let clamped = comments.first().ok_or("clamped comment")?;
    assert_eq!(clamped.id().as_str(), "comment-skewed");
    assert_eq!(clamped.created_at().as_str(), "2026-12-01T09:00:00.000Z");
    assert_eq!(clamped.updated_at().as_str(), "2026-12-01T09:00:00.000Z");

    let same_instant = comments.get(1).ok_or("same instant comment")?;
    assert_eq!(same_instant.id().as_str(), "comment-same-instant");
    assert_eq!(
        same_instant.created_at().as_str(),
        "2026-12-01T09:00:00.000Z"
    );
    assert_eq!(same_instant.updated_at().as_str(), "2026-12-01T09:00:00Z");

    let later = comments.get(2).ok_or("later comment")?;
    assert_eq!(later.id().as_str(), "comment-later");
    assert_eq!(later.created_at().as_str(), "2026-12-01T09:00:00.000Z");
    assert_eq!(later.updated_at().as_str(), "2026-12-01T09:05:00.000Z");
    Ok(())
}

#[test]
fn targeted_cleanup_reads_completed_issue_and_applies_exclusions() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_collect::linear::read_cleanup_issue;

    let mut transport = RecordingTransport::complete();
    let raw: serde_json::Value = serde_json::from_str(COMPLETE)?;
    let mut issue = raw
        .pointer("/data/issues/nodes/0")
        .ok_or("issue fixture")?
        .clone();
    *issue.pointer_mut("/state/type").ok_or("issue state")? = serde_json::json!("completed");
    transport.response.body = serde_json::json!({"data":{"issue":issue}}).to_string();
    let config = LinearConfig::new("ENG".to_owned())?;
    let ticket = read_cleanup_issue(&config, "ENG-42", &transport)?.ok_or("completed issue")?;
    assert_eq!(ticket.state().as_str(), "done");
    assert_eq!(read_cleanup_issue(&config, "OTHER-42", &transport)?, None);
    let config = config.with_exclusions(vec!["ENG-42".to_owned()], Vec::new());
    assert_eq!(read_cleanup_issue(&config, "ENG-42", &transport)?, None);
    assert_eq!(transport.calls.borrow().len(), 1);
    Ok(())
}
