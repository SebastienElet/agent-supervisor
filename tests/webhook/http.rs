use super::*;

#[test]
fn curl_sends_bearer_authorization_over_exact_json_bytes() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("curl-bearer")?;
    let binary = tmp.path().join("curl-probe");
    write_executable(
        &binary,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$0.args"
previous=
for arg in "$@"; do
    if [ "$previous" = --config ]; then
        printf '%s' "$arg" > "$0.config-path"
        cp -p "$arg" "$0.config"
        break
    fi
    previous=$arg
done
exec curl "$@"
"#,
    )?;
    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let secret = WebhookSecret::parse("unit-test-\"quoted\"-key\\with\\backslashes")?;
    let body = "{\n  \"message\": \"Héllo, webhook!\"\n}\n"
        .as_bytes()
        .to_vec();
    let request = WebhookRequest {
        url: WebhookUrl::parse(server.url("/hook"))?,
        secret,
        body: body.clone(),
    };

    assert!(!format!("{request:?}").contains("unit-test-\"quoted\"-key\\with\\backslashes"));
    let response =
        CurlWebhookTransport::with_binary(&binary, Duration::from_secs(5))?.send(&request)?;
    assert!(response.is_accepted());
    let args = fs::read_to_string(binary.with_extension("args"))?;
    assert!(!args.contains("unit-test-\"quoted\"-key\\with\\backslashes"));
    assert!(!args.contains("Authorization"));
    assert!(!args.contains("X-Hub-Signature-256"));
    let config_path = fs::read_to_string(binary.with_extension("config-path"))?;
    assert!(!Path::new(&config_path).exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(binary.with_extension("config"))?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let received = requests.first().ok_or("expected one HTTP request")?;
    assert_eq!(received.method, "POST");
    assert_eq!(received.target, "/hook");
    assert_eq!(received.body, body);
    assert_eq!(
        received.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        received.headers.get("authorization").map(String::as_str),
        Some("Bearer unit-test-\"quoted\"-key\\with\\backslashes")
    );
    assert!(!received.headers.contains_key("x-hub-signature-256"));
    assert!(!received.headers.contains_key("x-supervisor-signature"));
    assert!(!received.headers.contains_key("x-supervisor-timestamp"));
    assert!(!received.headers.contains_key("x-supervisor-delivery-id"));
    for header in ["authorization", "content-type"] {
        assert_eq!(
            received
                .raw_headers
                .lines()
                .filter(|line| {
                    line.split_once(':')
                        .is_some_and(|(name, _)| name.eq_ignore_ascii_case(header))
                })
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn curl_failure_redacts_bearer_secret_and_removes_private_config() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("curl-bearer-error")?;
    let binary = tmp.path().join("curl-error");
    write_executable(
        &binary,
        r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    if [ "$1" = --config ]; then
        shift
        printf '%s' "$1" > "$0.config-path"
        cat "$1" >&2
        break
    fi
    shift
done
cat > /dev/null
exit 7
"#,
    )?;
    let secret_raw = "unit-test-transport-secret";
    let request = WebhookRequest {
        url: WebhookUrl::parse("http://127.0.0.1/hook")?,
        secret: WebhookSecret::parse(secret_raw)?,
        body: b"{}".to_vec(),
    };
    let transport = CurlWebhookTransport::with_binary(&binary, Duration::from_secs(5))?;
    let Err(WebhookError::Transport { exit_code, detail }) = transport.send(&request) else {
        return Err("expected curl transport error".into());
    };
    assert_eq!(exit_code, Some(7));
    assert!(!detail.contains(secret_raw));
    assert!(detail.contains("Bearer [REDACTED]"));
    let config_path = fs::read_to_string(binary.with_extension("config-path"))?;
    assert!(!Path::new(&config_path).exists());
    Ok(())
}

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
