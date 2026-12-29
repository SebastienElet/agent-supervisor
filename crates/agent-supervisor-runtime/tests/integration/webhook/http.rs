use super::*;

pub(super) fn run_pr_pass(
    store: &StateStore,
    at: &Timestamp,
    ci_runs: Vec<CiRun>,
    comments: Vec<Comment>,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, RunError> {
    let Ok(herdr) = StaticHerdr::ok() else {
        return Err(RunError::InvalidConfig {
            reason: "failed to parse herdr fixture",
        });
    };
    let Ok(snap) = pr_snapshot(at, ci_runs, comments, Vec::new()) else {
        return Err(RunError::InvalidConfig {
            reason: "failed to construct PR snapshot",
        });
    };
    run_pass(
        store,
        at.clone(),
        &herdr,
        &StubAdapter::ok(snap),
        &StubCodexbar::codex_eligible(),
        dispatcher,
    )
}

fn assert_valid_authenticated_request(
    req: &RecordedHttpRequest,
    expected_path: &str,
    expected_ts: &Timestamp,
    secret_raw: &str,
) -> Result<WebhookPayload, Box<dyn Error>> {
    assert_eq!(req.method, "POST");
    assert_eq!(req.target, expected_path);
    assert_eq!(
        req.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        req.headers.get("authorization"),
        Some(&format!("Bearer {secret_raw}"))
    );
    assert!(!req.headers.contains_key("x-hub-signature-256"));

    let payload: WebhookPayload = serde_json::from_slice(&req.body)?;
    assert_eq!(payload.schema_version, WEBHOOK_SCHEMA_VERSION);
    assert_eq!(&payload.evaluated_at, expected_ts);
    Ok(payload)
}

pub(super) fn assert_single_decision_status(
    store: &StateStore,
    expected: DecisionStatus,
) -> Result<(), Box<dyn Error>> {
    let persisted = store.load_state()?.ok_or("expected state")?;
    assert_eq!(persisted.decisions().len(), 1);
    assert_eq!(
        persisted.decisions().first().map(DecisionRecord::status),
        Some(expected)
    );
    Ok(())
}

#[test]
fn local_server_receives_authenticated_post_and_transitions_pending_to_sent_on_2xx_only()
-> Result<(), Box<dyn Error>> {
    let tmp = temp_dir("authenticated-post-2xx")?;
    let store = tmp.store(RunMode::Live);
    let secret_raw = ephemeral_test_key("local-2xx");

    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
        PlannedHttpResponse::status(202, "Accepted", "{\"queued\":true}"),
    ])?;
    let dispatcher = dispatcher_for_server(
        &server.url("/routines/personal"),
        &secret_raw,
        Duration::from_secs(5),
    )?;

    let t0 = ts("2026-12-15T14:00:00Z")?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &dispatcher)?;
    assert!(server.requests().is_empty());

    let t1 = ts("2026-12-15T14:02:00Z")?;
    let c1 = comment("c-1", "alice", &t1)?;
    let pass1 = run_pr_pass(&store, &t1, Vec::new(), vec![c1.clone()], &dispatcher)?;
    assert_eq!(pass1.status, RunStatus::Evaluated);
    assert_eq!(pass1.counters.wakeups, 1);
    assert_eq!(pass1.sent_decisions.len(), 1);
    assert!(pass1.pending_decisions.is_empty());

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let req = requests.first().ok_or("expected one HTTP request")?;
    let payload = assert_valid_authenticated_request(req, "/routines/personal", &t1, &secret_raw)?;
    assert_eq!(payload.evaluated_at, t1);
    assert_eq!(payload.recommended_agent, Agent::Codex);
    assert_eq!(payload.decision_count, 1);
    let meta = payload.decisions.first().ok_or("expected decision meta")?;
    assert_eq!(meta.kind.as_str(), KIND_PR_COMMENT);
    assert_eq!(meta.event_count, 1);
    assert_eq!(meta.attempt, 1);

    let persisted = store.load_state()?.ok_or("expected persisted state")?;
    let decision = persisted.decisions().first().ok_or("expected decision")?;
    assert_eq!(decision.status(), DecisionStatus::Sent);
    assert_eq!(decision.id().as_str(), meta.id.as_str());
    let observations: serde_json::Value =
        store.load_observations()?.ok_or("expected observations")?;
    assert_eq!(
        observations
            .pointer("/passes/1/webhook_delivery/status_code")
            .and_then(serde_json::Value::as_u64),
        Some(200)
    );
    assert_eq!(
        observations
            .pointer("/passes/1/webhook_delivery/delivery_id")
            .and_then(serde_json::Value::as_str),
        Some(payload.delivery_id.as_str())
    );

    let t2 = ts("2026-12-15T14:12:00Z")?;
    let c2 = comment("c-2", "bob", &t2)?;
    let pass2 = run_pr_pass(&store, &t2, Vec::new(), vec![c1, c2], &dispatcher)?;
    assert_eq!(pass2.plan.ok_or("plan")?.capacity.active.used, 0);
    assert_eq!(pass2.counters.wakeups, 1);
    assert_eq!(pass2.sent_decisions.len(), 1);
    assert_eq!(server.requests().len(), 2);
    Ok(())
}
