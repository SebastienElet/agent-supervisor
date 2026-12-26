use super::*;

#[test]
fn default_threshold_is_three_hours_and_config_is_adjustable_with_strict_validation()
-> Result<(), Box<dyn Error>> {
    assert_eq!(DEFAULT_BLOCKED_THRESHOLD_SECS, 10_800);
    assert_eq!(DEFAULT_BLOCKED_THRESHOLD, Duration::from_hours(3));
    assert_eq!(
        BlockedConfig::default().threshold(),
        DEFAULT_BLOCKED_THRESHOLD
    );
    assert!(matches!(
        BlockedConfig::new(Duration::ZERO),
        Err(RunError::InvalidConfig { .. })
    ));
    assert!(matches!(
        BlockedConfig::from_secs(0),
        Err(RunError::InvalidConfig { .. })
    ));

    let custom_config = BlockedConfig::from_secs(45 * 60)?;
    assert_eq!(custom_config.threshold(), Duration::from_mins(45));

    let tmp = TempDir::new("custom-threshold")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-31T23:30:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let pr = PrBuilder::open(11, 'a', "2026-12-31T23:30:00Z").build()?;

    let baseline = run_pr_pass(
        &store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        custom_config,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert_eq!(baseline.counters.decisions_created, 0);

    let before_threshold = clock.advance(Duration::from_secs(45 * 60 - 1))?;
    let p_before = run_pr_pass(
        &store,
        before_threshold,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        custom_config,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_before.counters.decisions_created, 0);
    assert_eq!(p_before.counters.decisions_needed, 0);

    let exact_year_rollover = clock.advance(Duration::from_secs(1))?;
    assert_eq!(exact_year_rollover.as_str(), "2027-01-01T00:15:00Z");
    let p_exact = run_pr_pass(
        &store,
        exact_year_rollover,
        &empty_herdr,
        vec![pr],
        Vec::new(),
        custom_config,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_exact.counters.decisions_created, 0);
    assert_eq!(p_exact.counters.decisions_needed, 0);
    let diagnostics = read_blocked_state(store.paths())?.ok_or("blocked state")?;
    assert!(
        diagnostics
            .works()
            .values()
            .any(|work| work.declared_decision_id.is_some())
    );

    Ok(())
}

fn claim_sent_decisions(
    store: &StateStore,
    decision_ids: &[agent_supervisor_store::store::DecisionId],
    clock: &ManualClock,
) -> Result<(), Box<dyn Error>> {
    let claims = ClaimStore::from_store(store);
    let exec_id = ExecutionId::parse("blocked-test-routine")?;
    for decision_id in decision_ids {
        let _ = claims.try_acquire(decision_id, ClaimNumber::first(), &exec_id, clock)?;
    }
    Ok(())
}

#[test]
fn declares_blocked_at_exact_three_hour_boundary_and_emits_only_once_while_unchanged()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("exact-3h-once")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let agent = make_agent(&AgentSpec {
        terminal_id: "term_0004",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 10,
        completion_seq: None,
        focused: true,
        revision: 1,
    })?;
    let herdr = herdr_snapshot(vec![agent])?;
    let pr = PrBuilder::open(42, 'a', "2026-12-16T08:00:00Z").build()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();

    let p0 = run_pass(
        &store,
        clock.now()?,
        &StubHerdr::new(herdr.clone()),
        &StubAdapter::new(adapter_result(clock.now()?, vec![pr.clone()], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p0.status, RunStatus::BaselineInitialized);

    let t_before = clock.advance(Duration::from_secs(3 * 3600 - 1))?;
    let p1 = run_pass(
        &store,
        t_before.clone(),
        &StubHerdr::new(herdr.clone()),
        &StubAdapter::new(adapter_result(t_before, vec![pr.clone()], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 0);
    assert_eq!(p1.counters.wakeups, 0);

    let t_exact = clock.advance(Duration::from_secs(1))?;
    let p2 = run_pass(
        &store,
        t_exact.clone(),
        &StubHerdr::new(herdr.clone()),
        &StubAdapter::new(adapter_result(t_exact, vec![pr.clone()], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p2.counters.events_detected, 0);
    assert_eq!(p2.counters.decisions_created, 1);
    assert_eq!(p2.counters.decisions_needed, 1);
    assert_eq!(p2.counters.wakeups, 1);
    assert_eq!(p2.sent_decisions.len(), 1);
    assert_eq!(p2.pending_decisions.len(), 0);
    assert_eq!(dispatcher.batches().len(), 1);
    claim_sent_decisions(&store, &p2.sent_decisions, &clock)?;

    let t_later = clock.advance(Duration::from_hours(3))?;
    let p3 = run_pass(
        &store,
        t_later.clone(),
        &StubHerdr::new(herdr.clone()),
        &StubAdapter::new(adapter_result(t_later, vec![pr.clone()], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p3.counters.decisions_created, 0);
    assert_eq!(p3.counters.decisions_needed, 0);
    assert_eq!(p3.counters.wakeups, 0);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected live lock".into());
    };
    let mut state = lock.load_state()?.ok_or("expected state")?;
    let handled_at = clock.advance(Duration::from_mins(1))?;
    for decision_id in &p2.sent_decisions {
        state.mark_decision_handled(decision_id, handled_at.clone(), None, None)?;
    }
    lock.save_state(&state)?;
    lock.release()?;

    let t_after_handled = clock.advance(Duration::from_hours(4))?;
    let p4 = run_pass(
        &store,
        t_after_handled.clone(),
        &StubHerdr::new(herdr),
        &StubAdapter::new(adapter_result(t_after_handled, vec![pr], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p4.counters.decisions_created, 0);
    assert_eq!(p4.counters.decisions_needed, 0);
    assert_eq!(p4.counters.wakeups, 0);

    let persisted = store.load_state()?.ok_or("expected state")?;
    assert_eq!(persisted.decisions().len(), 0);
    assert_eq!(persisted.history().len(), 1);
    assert!(
        persisted
            .history()
            .iter()
            .all(|d| d.status() == DecisionStatus::Handled)
    );
    Ok(())
}

fn observe_combined_none(
    tracker: &mut BlockedTracker,
    clock: &ManualClock,
    pr: &PullRequest,
    agent: &AgentSnapshot,
) -> Result<(), Box<dyn Error>> {
    let eval = tracker.evaluate_with_clock(
        clock,
        vec![WorkObservation::from_pull_request_and_agent(pr, agent)],
        |_| false,
        |_| None,
    )?;
    assert!(eval.new_decisions.is_empty());
    Ok(())
}

#[test]
fn each_progress_signal_herdr_sha_ci_and_review_resets_the_three_hour_timer()
-> Result<(), Box<dyn Error>> {
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let mut tracker = BlockedTracker::new(RunMode::Live, clock.now()?, BlockedConfig::default());

    let mut agent = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 1,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let mut pr = PrBuilder::open(100, 'a', "2026-12-16T08:00:00Z").build()?;

    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(150))?;
    agent = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 2,
        completion_seq: Some(2),
        focused: false,
        revision: 1,
    })?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(30))?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_hours(2))?;
    pr = PrBuilder::open(100, 'b', "2026-12-16T13:00:00Z").build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(30))?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_hours(2))?;
    pr = PrBuilder::open(100, 'b', "2026-12-16T15:30:00Z")
        .ci(ci_run("ci-1", "ci", 1, CiStatus::Queued, None, None)?)
        .build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(150))?;
    let failed_ci = ci_run(
        "ci-1",
        "ci",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        Some("2026-12-16T18:00:00Z"),
    )?;
    pr = PrBuilder::open(100, 'b', "2026-12-16T18:00:00Z")
        .ci(failed_ci.clone())
        .build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(150))?;
    pr = PrBuilder::open(100, 'b', "2026-12-16T20:30:00Z")
        .ci(failed_ci)
        .review(review(
            "rev-1",
            "alice",
            ReviewDecision::ChangesRequested,
            Some("2026-12-16T20:25:00Z"),
        )?)
        .build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_secs(3 * 3600 - 1))?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_secs(1))?;
    let stalled = tracker.evaluate_with_clock(
        &clock,
        vec![WorkObservation::from_pull_request_and_agent(&pr, &agent)],
        |_| false,
        |_| None,
    )?;
    assert_eq!(stalled.new_decisions.len(), 1);
    let decision = stalled.new_decisions.first().ok_or("expected decision")?;
    assert_eq!(decision.kind().as_str(), KIND_DECLARED_BLOCKED);
    assert_eq!(decision.event_ids().len(), 2);
    Ok(())
}

#[test]
fn non_progress_changes_and_reordered_lists_do_not_reset_timer() -> Result<(), Box<dyn Error>> {
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let mut tracker = BlockedTracker::new(RunMode::DryRun, clock.now()?, BlockedConfig::default());

    let ci_a = ci_run(
        "ci-a",
        "lint",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Success),
        Some("2026-12-16T07:55:00Z"),
    )?;
    let ci_b = ci_run(
        "ci-b",
        "test",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        Some("2026-12-16T07:56:00Z"),
    )?;
    let rev_a = review(
        "rev-a",
        "alice",
        ReviewDecision::Commented,
        Some("2026-12-16T07:57:00Z"),
    )?;
    let rev_b = review(
        "rev-b",
        "bob",
        ReviewDecision::Approved,
        Some("2026-12-16T07:58:00Z"),
    )?;

    let agent_t0 = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 5,
        completion_seq: None,
        focused: false,
        revision: 10,
    })?;
    let pr_t0 = PrBuilder::open(7, 'a', "2026-12-16T08:00:00Z")
        .title("Original title")
        .ci(ci_a.clone())
        .ci(ci_b.clone())
        .review(rev_a.clone())
        .review(rev_b.clone())
        .build()?;

    observe_combined_none(&mut tracker, &clock, &pr_t0, &agent_t0)?;

    let _ = clock.advance(Duration::from_hours(2))?;
    let agent_t1 = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 5,
        completion_seq: None,
        focused: true,
        revision: 99,
    })?;
    let pr_t1 = PrBuilder::open(7, 'a', "2026-12-16T10:00:00Z")
        .title("Edited title only")
        .ci(ci_b)
        .ci(ci_a)
        .review(rev_b)
        .review(rev_a)
        .comment(Comment::new(
            ExternalId::parse("c-1")?,
            ActorId::parse("bob")?,
            ts("2026-12-16T09:50:00Z")?,
            ts("2026-12-16T09:50:00Z")?,
        )?)
        .task(PullRequestTask::new(
            ExternalId::parse("task-1")?,
            TaskState::Open,
            NonEmptyText::parse("Follow-up note")?,
            Some(ts("2026-12-16T09:55:00Z")?),
        ))
        .build()?;

    observe_combined_none(&mut tracker, &clock, &pr_t1, &agent_t1)?;

    let _ = clock.advance(Duration::from_hours(1))?;
    let eval_3h = tracker.evaluate_with_clock(
        &clock,
        vec![WorkObservation::from_pull_request_and_agent(
            &pr_t1, &agent_t1,
        )],
        |_| false,
        |_| None,
    )?;
    assert_eq!(eval_3h.new_decisions.len(), 1);
    Ok(())
}

#[test]
fn operator_notifications_never_reserve_an_agent() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_store::planning::{Reservation, ReservationDelivery};

    let tmp = TempDir::new("observed-stall")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let pr = PrBuilder::open(18, 'a', clock.now()?.as_str()).build()?;
    let work = format!("pr:{}", pr.key());
    let agent = make_agent(&AgentSpec {
        terminal_id: "term_review",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 10,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let herdr = StubHerdr::new(herdr_snapshot(vec![agent])?);
    let dispatcher = RecordingDispatcher::accepting();
    let pass = || -> Result<RunReport, Box<dyn Error>> {
        let adapter = StubAdapter::new(adapter_result(clock.now()?, vec![pr.clone()], vec![])?);
        Ok(agent_supervisor_runtime::run::run_pass(
            &store,
            clock.now()?,
            &herdr,
            &adapter,
            &StubCodexbar::codex_eligible(),
            &dispatcher,
        )?)
    };
    pass()?;
    clock.advance(DEFAULT_BLOCKED_THRESHOLD)?;
    let sent = pass()?.sent_decisions;
    let id = sent.first().ok_or("missing stall notification")?;
    let state = store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.find_decision(id).ok_or("decision")?.kind().as_str(),
        KIND_DECLARED_BLOCKED
    );
    assert!(state.planning().reservations.is_empty());
    clock.advance(Duration::from_mins(1))?;
    assert_eq!(pass()?.plan.ok_or("plan")?.capacity.active.used, 0);
    claim_sent_decisions(&store, &sent, &clock)?;
    clock.advance(Duration::from_mins(1))?;
    assert_eq!(pass()?.plan.ok_or("plan")?.capacity.active.used, 0);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected live lock".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state.planning_mut().reservations.insert(
        work.clone(),
        Reservation {
            candidate_id: id.to_string(),
            work_id: work,
            repository: pr.repository().clone(),
            reserved_at: clock.now()?,
            delivery: ReservationDelivery::Dispatched,
            active: true,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;
    clock.advance(Duration::from_mins(1))?;
    assert_eq!(pass()?.plan.ok_or("plan")?.capacity.active.used, 0);
    assert!(
        store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .values()
            .all(|reservation| !reservation.active)
    );
    assert_eq!(dispatcher.batches().len(), 1);
    Ok(())
}
