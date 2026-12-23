use super::*;

#[test]
fn corrupt_state_and_mode_mismatch_fail_closed_without_mutating_state() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("fail-closed")?;
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let pr = PrBuilder::open(12, 'a', "2026-12-16T08:00:00Z").build()?;

    let _ = run_pr_pass(
        &dry_store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        BlockedConfig::default(),
        &DisabledWakeupDispatcher,
    )?;
    let _ = run_pr_pass(
        &live_store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        BlockedConfig::default(),
        &DisabledWakeupDispatcher,
    )?;

    let live_state_bytes = fs::read(live_store.paths().state_file())?;
    let dry_blocked_file = dry_store.paths().state_dir().join(BLOCKED_STATE_FILE_NAME);
    let live_blocked_file = live_store.paths().state_dir().join(BLOCKED_STATE_FILE_NAME);
    fs::copy(&dry_blocked_file, &live_blocked_file)?;

    let t_next = clock.advance(Duration::from_mins(1))?;
    assert!(matches!(
        run_pass(
            &live_store,
            t_next.clone(),
            &StubHerdr::new(empty_herdr.clone()),
            &StubAdapter::new(adapter_result(
                t_next.clone(),
                vec![pr.clone()],
                Vec::new()
            )?),
            &StubCodexbar::codex_eligible(),
            &DisabledWakeupDispatcher,
        ),
        Err(RunError::Store(_))
    ));
    assert_eq!(fs::read(live_store.paths().state_file())?, live_state_bytes);

    fs::write(&live_blocked_file, b"{corrupt")?;
    assert!(matches!(
        run_pass(
            &live_store,
            t_next.clone(),
            &StubHerdr::new(empty_herdr),
            &StubAdapter::new(adapter_result(t_next, vec![pr], Vec::new())?),
            &StubCodexbar::codex_eligible(),
            &DisabledWakeupDispatcher,
        ),
        Err(RunError::Store(_))
    ));
    assert_eq!(fs::read(live_store.paths().state_file())?, live_state_bytes);
    Ok(())
}

#[test]
fn clock_regression_duplicate_keys_and_malformed_blocked_schema_fail_closed()
-> Result<(), Box<dyn Error>> {
    let pr = PrBuilder::open(12, 'a', "2026-12-16T08:00:00Z").build()?;
    let mut tracker = BlockedTracker::new(
        RunMode::Live,
        ts("2026-12-16T10:00:00Z")?,
        BlockedConfig::default(),
    );
    assert!(matches!(
        tracker.evaluate_at(
            ts("2026-12-16T09:59:59Z")?,
            vec![WorkObservation::from_pull_request(&pr)],
            |_| false,
            |_| None,
        ),
        Err(RunError::ClockRegression { .. })
    ));
    assert!(matches!(
        tracker.evaluate_at(
            ts("2026-12-16T10:00:00Z")?,
            vec![
                WorkObservation::from_pull_request(&pr),
                WorkObservation::from_pull_request(&pr),
            ],
            |_| false,
            |_| None,
        ),
        Err(RunError::InvalidConfig { .. })
    ));

    let bad_schema = json!({
        "schema_version": 99,
        "mode": "live",
        "updated_at": "2026-12-16T10:00:00Z",
        "works": {}
    });
    assert!(serde_json::from_value::<BlockedTrackerState>(bad_schema).is_err());

    let bad_work = json!({
        "schema_version": 1,
        "mode": "live",
        "updated_at": "2026-12-16T10:00:00Z",
        "works": {
            "herdr:term_1": {
                "progress": { "herdr": null, "pr": null },
                "last_progress_at": "2026-12-16T10:00:00Z",
                "declared_decision_id": null
            }
        }
    });
    assert!(serde_json::from_value::<BlockedTrackerState>(bad_work).is_err());

    for invalid_key in ["", "unknown:foo", "pr:github:bad", "herdr:has space"] {
        assert!(invalid_key.parse::<WorkKey>().is_err());
    }
    Ok(())
}

#[test]
fn cli_exposes_and_validates_blocked_after_secs() -> Result<(), Box<dyn Error>> {
    let help = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["run", "--help"])
        .output()?;
    assert!(help.status.success());
    let help_text = String::from_utf8(help.stdout)?;
    assert!(help_text.contains("--blocked-after-secs"));

    let zero = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--blocked-after-secs",
            "0",
        ])
        .output()?;
    assert_eq!(zero.status.code(), Some(1));
    assert!(zero.stdout.is_empty());
    assert!(!zero.stderr.is_empty());
    Ok(())
}

#[test]
fn reported_blocked_creates_one_decision_immediately_and_resets_on_progress()
-> Result<(), Box<dyn Error>> {
    let mut state = BlockedTrackerState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    let mut spec = AgentSpec {
        terminal_id: "work-bot",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 1,
        completion_seq: None,
        focused: false,
        revision: 1,
    };
    state.seed_baseline(
        ts("2026-12-15T14:00:00Z")?,
        vec![WorkObservation::from_herdr_agent(&make_agent(&spec)?)],
    )?;
    spec.status = AgentStatus::Blocked;
    spec.state_change_seq = 2;
    let observe = |state: &mut BlockedTrackerState, minute: u8, spec: &AgentSpec<'_>| {
        state
            .evaluate_observations(
                ts(&format!("2026-12-15T14:{minute:02}:00Z"))?,
                BlockedConfig::default(),
                vec![WorkObservation::from_herdr_agent(&make_agent(spec)?)],
                |_| false,
                |_| None,
            )
            .map_err(Into::<Box<dyn Error>>::into)
    };
    assert_eq!(observe(&mut state, 1, &spec)?.new_decisions.len(), 1);
    assert!(observe(&mut state, 2, &spec)?.new_decisions.is_empty());
    spec.status = AgentStatus::Working;
    spec.state_change_seq = 3;
    assert_eq!(observe(&mut state, 3, &spec)?.obsolete_decisions.len(), 1);
    spec.status = AgentStatus::Blocked;
    spec.state_change_seq = 4;
    assert_eq!(observe(&mut state, 4, &spec)?.new_decisions.len(), 1);
    Ok(())
}

#[test]
fn reported_blocked_wakes_without_quota_and_respects_the_usual_debounce()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("reported-blocked-debounce")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let mut spec = AgentSpec {
        terminal_id: "work-bot",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 1,
        completion_seq: None,
        focused: false,
        revision: 1,
    };
    let pass = |minute: u8, spec: &AgentSpec<'_>| -> Result<RunReport, Box<dyn Error>> {
        let at = ts(&format!("2026-12-15T14:{minute:02}:00Z"))?;
        Ok(run_pass(
            &store,
            at.clone(),
            &StubHerdr::new(herdr_snapshot(vec![make_agent(spec)?])?),
            &StubAdapter::new(adapter_result(at, vec![], vec![])?),
            &StubCodexbar {
                usage: HashMap::new(),
                guard: HashMap::new(),
            },
            &dispatcher,
        )?)
    };
    pass(0, &spec)?;
    spec.status = AgentStatus::Blocked;
    spec.state_change_seq = 2;
    let immediate = pass(1, &spec)?;
    assert_eq!(immediate.counters.decisions_created, 1);
    assert_eq!(immediate.counters.wakeups, 1);
    spec.state_change_seq = 3;
    assert_eq!(pass(2, &spec)?.counters.wakeups, 0);
    assert_eq!(pass(11, &spec)?.counters.wakeups, 1);
    assert_eq!(dispatcher.batches().len(), 2);
    let persisted = store.load_state()?.ok_or("state")?;
    assert_eq!(persisted.planning().incidents.incidents.len(), 1);
    let incident = persisted
        .planning()
        .incidents
        .incidents
        .values()
        .next()
        .ok_or("incident")?;
    assert_eq!(incident.task, "herdr:work-bot");
    assert_eq!(incident.blocked_seconds, 600);
    assert_eq!(
        incident.publication,
        agent_supervisor_store::incidents::Publication::Arbitration
    );
    Ok(())
}

#[test]
fn a_reported_blocked_agent_is_queued_on_the_initial_baseline() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("initial-blocked")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = ts("2026-12-15T14:00:00Z")?;
    let agent = make_agent(&AgentSpec {
        terminal_id: "work-bot",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Blocked,
        state_change_seq: 2,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let baseline = run_pass(
        &store,
        at.clone(),
        &StubHerdr::new(herdr_snapshot(vec![agent])?),
        &StubAdapter::new(adapter_result(at, vec![], vec![])?),
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert_eq!(baseline.counters.decisions_created, 1);
    assert_eq!(baseline.pending_decisions.len(), 1);
    assert!(
        store
            .load_state()?
            .ok_or("state")?
            .decisions()
            .iter()
            .all(|decision| decision.kind().as_str() == KIND_DECLARED_BLOCKED)
    );
    Ok(())
}
