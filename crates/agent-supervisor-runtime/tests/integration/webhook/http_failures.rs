use super::*;

#[test]
fn non_2xx_redirect_network_error_and_timeout_keep_decision_pending() -> Result<(), Box<dyn Error>>
{
    let tmp = temp_dir("non-2xx-stays-pending")?;
    let store = tmp.store(RunMode::Live);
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
        let observations: serde_json::Value =
            store.load_observations()?.ok_or("expected observations")?;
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
