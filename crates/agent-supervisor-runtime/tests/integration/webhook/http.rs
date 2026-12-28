use super::*;

pub fn run_pr_pass(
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

#[test]
fn local_server_receives_authenticated_post_and_transitions_pending_to_sent_on_2xx_only()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("authenticated-post-2xx")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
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
    assert!(
        persisted
            .planning()
            .reservations
            .values()
            .all(|reservation| !reservation.active)
    );
    let decision = persisted.decisions().first().ok_or("expected decision")?;
    assert_eq!(decision.status(), DecisionStatus::Sent);
    assert_eq!(decision.id().as_str(), meta.id.as_str());
    let observations: serde_json::Value = serde_json::from_slice(&fs::read(
        store.paths().state_dir().join("observations.json"),
    )?)?;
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

pub fn assert_single_decision_status(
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
fn non_2xx_redirect_network_error_and_timeout_keep_decision_pending() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("non-2xx-stays-pending")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let secret_raw = ephemeral_test_key("failures");

    let redirect_target =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(503, "Service Unavailable", "{\"error\":\"down\"}"),
        PlannedHttpResponse::status(401, "Unauthorized", "{\"error\":\"bad sig\"}"),
        PlannedHttpResponse::status(429, "Too Many Requests", "{}"),
        PlannedHttpResponse::redirect(&redirect_target.url("/should-not-follow")),
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}")
            .with_delay(Duration::from_millis(600)),
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
    ])?;

    let fast_timeout_dispatcher = dispatcher_for_server(
        &server.url("/hook"),
        &secret_raw,
        Duration::from_millis(250),
    )?;
    let normal_dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;

    let t0 = ts("2026-12-15T14:00:00Z")?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &normal_dispatcher)?;

    let c1 = comment("c-fail", "alice", &ts("2026-12-15T14:02:00Z")?)?;
    for (minute, expected_http) in [(2_u8, "503"), (4, "401"), (6, "429"), (8, "302")] {
        let now = ts(&format!("2026-12-15T14:{minute:02}:00Z"))?;
        let Err(err) = run_pr_pass(
            &store,
            &now,
            Vec::new(),
            vec![c1.clone()],
            &normal_dispatcher,
        ) else {
            return Err(format!("non-2xx HTTP {expected_http} must fail wakeup dispatch").into());
        };
        let msg = err.to_string();
        assert!(
            msg.contains(expected_http),
            "expected HTTP {expected_http} in `{msg}`"
        );
        assert!(!msg.contains(&secret_raw));
        assert_single_decision_status(&store, DecisionStatus::Pending)?;
        let observations: serde_json::Value = serde_json::from_slice(&fs::read(
            store.paths().state_dir().join("observations.json"),
        )?)?;
        let last = observations
            .get("passes")
            .and_then(serde_json::Value::as_array)
            .and_then(|passes| passes.last())
            .ok_or("last pass")?;
        assert_eq!(
            last.get("webhook_rejected_status")
                .and_then(serde_json::Value::as_u64),
            Some(expected_http.parse()?)
        );
    }
    assert!(
        redirect_target.requests().is_empty(),
        "302 redirect must never be followed"
    );

    let t_timeout = ts("2026-12-15T14:10:00Z")?;
    let Err(timeout_err) = run_pr_pass(
        &store,
        &t_timeout,
        Vec::new(),
        vec![c1.clone()],
        &fast_timeout_dispatcher,
    ) else {
        return Err("slow server must time out".into());
    };
    assert!(timeout_err.to_string().contains("timed out"));
    assert_single_decision_status(&store, DecisionStatus::Pending)?;

    relaunch_pending(&store, "2026-12-15T14:11:00Z")?;
    let closed_listener = TcpListener::bind("127.0.0.1:0")?;
    let closed_addr = closed_listener.local_addr()?;
    drop(closed_listener);
    let unreachable_dispatcher = dispatcher_for_server(
        &format!("http://{closed_addr}/hook"),
        &secret_raw,
        Duration::from_secs(2),
    )?;
    let t_net = ts("2026-12-15T14:12:00Z")?;
    let Err(net_err) = run_pr_pass(
        &store,
        &t_net,
        Vec::new(),
        vec![c1.clone()],
        &unreachable_dispatcher,
    ) else {
        return Err("unreachable endpoint must fail".into());
    };
    assert!(!net_err.to_string().contains(&secret_raw));
    assert_single_decision_status(&store, DecisionStatus::Pending)?;

    relaunch_pending(&store, "2026-12-15T14:13:00Z")?;
    let t_recover = ts("2026-12-15T14:14:00Z")?;
    let ok_report = run_pr_pass(&store, &t_recover, Vec::new(), vec![c1], &normal_dispatcher)?;
    assert_eq!(ok_report.counters.wakeups, 1);
    assert_eq!(ok_report.sent_decisions.len(), 1);
    assert_single_decision_status(&store, DecisionStatus::Sent)?;
    Ok(())
}

fn relaunch_pending(store: &StateStore, at: &str) -> Result<(), Box<dyn Error>> {
    let state = store.load_state()?.ok_or("state")?;
    let pending = state.decisions().first().ok_or("pending")?.id();
    agent_supervisor_runtime::control::relaunch(store, pending, &ts(at)?)?;
    Ok(())
}
