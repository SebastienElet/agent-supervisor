use super::*;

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
fn reported_blocked_without_a_question_is_recorded_without_a_wakeup() -> Result<(), Box<dyn Error>>
{
    let tmp = TempRoot::new("blocked", "reported-blocked-debounce")?;
    let store = tmp.store(RunMode::Live);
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
        let adapter = StaticAdapter::ok(github_adapter(&at, Vec::new(), Vec::new(), Vec::new())?);
        Ok(run_pass(
            &store,
            at,
            &StaticHerdr::from_snapshot(herdr_snapshot(vec![make_agent(spec)?])?),
            &adapter,
            &StubCodexbar::all_unavailable(),
            &dispatcher,
        )?)
    };
    pass(0, &spec)?;
    spec.status = AgentStatus::Blocked;
    spec.state_change_seq = 2;
    let immediate = pass(1, &spec)?;
    assert_eq!(immediate.counters.decisions_created, 1);
    assert_eq!(immediate.counters.wakeups, 0);
    spec.state_change_seq = 3;
    assert_eq!(pass(2, &spec)?.counters.wakeups, 0);
    assert_eq!(pass(11, &spec)?.counters.wakeups, 0);
    assert!(dispatcher.batches().is_empty());
    Ok(())
}

#[test]
fn a_reported_blocked_agent_is_queued_on_the_initial_baseline() -> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "initial-blocked")?;
    let store = tmp.store(RunMode::Live);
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
    let adapter = StaticAdapter::ok(github_adapter(&at, Vec::new(), Vec::new(), Vec::new())?);
    let baseline = run_pass(
        &store,
        at,
        &StaticHerdr::from_snapshot(herdr_snapshot(vec![agent])?),
        &adapter,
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
