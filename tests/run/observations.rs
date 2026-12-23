use super::*;

#[test]
fn health_keeps_http_status_but_never_copies_raw_error_bodies() -> Result<(), Box<dyn Error>> {
    struct Unauthorized;
    impl AdapterSource for Unauthorized {
        fn adapter_id(&self) -> AdapterId {
            AdapterId::Github
        }
        fn collect(
            &self,
            _: Option<&ApiConsumption>,
            _: Timestamp,
        ) -> Result<AdapterResult, RunError> {
            Err(RunError::Digest(DigestError::HttpStatus {
                status: 401,
                body: "synthetic-private-diagnostic".to_owned(),
            }))
        }
    }
    let tmp = TempDir::new("health-errors")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    assert!(
        run_pass(
            &store,
            ts("2026-12-15T14:00:00Z")?,
            &StaticHerdr::ok()?,
            &Unauthorized,
            &StubCodexbar::all_unavailable(),
            &RecordingDispatcher::accepting()
        )
        .is_err()
    );
    let observed = fs::read_to_string(tmp.path().join("observations.json"))?;
    assert!(observed.contains("http_401"));
    assert!(!observed.contains("synthetic-private-diagnostic"));
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(tmp.path())
        .env_clear()
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("http_401"));
    Ok(())
}

#[test]
fn operator_requests_keep_active_and_expired_leases_intact() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_store::claims::{ClaimStore, ExecutionId, ManualClock};
    let tmp = TempDir::new("operator-lease")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let initial = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![PrBuilder::open(42, 'a', "2026-12-15T14:00:00Z").build()?],
        Vec::new(),
        Vec::new(),
    )?;
    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        initial,
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    let snapshot = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            PrBuilder::open(42, 'a', "2026-12-15T14:02:00Z")
                .comment(comment("new", "alice", "2026-12-15T14:02:00Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let sent = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    let id = sent.sent_decisions.first().ok_or("sent")?;
    let state = store.load_state()?.ok_or("state")?;
    let decision = state.find_decision(id).ok_or("decision")?;
    let claims = ClaimStore::from_store(&store);
    let _ = claims.try_acquire_for_decision(
        decision,
        &ExecutionId::parse("neutral-session")?,
        &ManualClock::new(ts("2026-12-15T14:03:00Z")?),
    )?;
    let lease = fs::read(store.paths().claim_path(id))?;
    agent_supervisor_runtime::control::ignore(&store, id)?;
    agent_supervisor_runtime::control::ignore(&store, id)?;
    fs::write(tmp.path().join("ignored/.request-partial"), b"[")?;
    let ignored = run_with_result(
        &store,
        "2026-12-15T14:04:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(ignored.counters.wakeups, 0);
    assert_eq!(fs::read(store.paths().claim_path(id))?, lease);
    assert_eq!(
        store
            .load_state()?
            .ok_or("state")?
            .find_decision(id)
            .ok_or("decision")?
            .status(),
        DecisionStatus::Sent
    );
    agent_supervisor_runtime::control::relaunch(&store, id, &ts("2026-12-15T14:04:00Z")?)?;
    agent_supervisor_runtime::control::relaunch(&store, id, &ts("2026-12-15T14:04:00Z")?)?;
    assert!(
        agent_supervisor_runtime::control::relaunch(&store, id, &ts("2026-12-15T14:04:01Z")?)
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(tmp.path().join("relaunch").join(id.as_str()))?,
        "2026-12-15T14:04:00Z"
    );
    fs::write(tmp.path().join("relaunch/.request-partial"), b"2026-")?;
    for at in ["2026-12-15T14:05:00Z", "2026-12-15T14:35:00Z"] {
        let report = run_with_result(
            &store,
            at,
            snapshot.clone(),
            &StubCodexbar::codex_eligible(),
            &dispatcher,
        )?;
        assert_eq!(report.counters.wakeups, 0);
        assert_eq!(fs::read(store.paths().claim_path(id))?, lease);
        assert!(tmp.path().join("relaunch").join(id.as_str()).exists());
    }
    assert_eq!(dispatcher.batches().len(), 1);
    Ok(())
}

#[test]
fn cancelled_ci_observation_records_why_no_decision_was_created() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("cancelled-ci-observation")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let before = "2026-12-15T14:00:00Z";
    let after = "2026-12-15T14:02:00Z";
    let running = PrBuilder::open(42, 'a', before)
        .ci(ci_running("check", "CI", 1, before)?)
        .build()?;
    let cancelled = PrBuilder::open(42, 'a', after)
        .ci(ci_done("check", "CI", 1, CiConclusion::Cancelled, after)?)
        .build()?;
    run_with_result(
        &store,
        before,
        adapter_result(before, vec![running], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;
    let report = run_with_result(
        &store,
        after,
        adapter_result(after, vec![cancelled], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(report.counters.events_detected, 1);
    assert!(report.created_decisions.is_empty());
    assert_eq!(report.counters.wakeups, 0);
    let event = report
        .new_events
        .first()
        .ok_or("cancelled event")?
        .to_string();
    let observations: serde_json::Value = serde_json::from_slice(&fs::read(
        store.paths().state_dir().join("observations.json"),
    )?)?;
    let reasons = observations
        .pointer("/passes/1/event_reasons")
        .ok_or("evaluation reasons")?;
    assert_eq!(
        reasons.get(event).and_then(serde_json::Value::as_str),
        Some("CI conclusion does not require a decision")
    );
    Ok(())
}
