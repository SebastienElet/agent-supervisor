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
        include_str!("../../../../tests/fixtures/linear/partial_errors.json"),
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
        include_str!("../../../../tests/fixtures/linear/rate_limited.json").to_owned();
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
