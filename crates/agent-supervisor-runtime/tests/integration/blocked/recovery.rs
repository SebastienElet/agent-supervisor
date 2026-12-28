use super::*;

fn diagnostic_stall(
    store: &StateStore,
    key: &WorkKey,
) -> Result<Option<agent_supervisor_store::store::DecisionId>, Box<dyn Error>> {
    Ok(read_blocked_state(store.paths())?
        .ok_or("blocked state")?
        .works()
        .get(key)
        .and_then(|work| work.declared_decision_id.clone()))
}

#[test]
fn dry_run_tracks_pr_inactivity_without_creating_operator_decisions() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("simulated-blocked-obsolete")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let herdr = StubHerdr::new(herdr_snapshot(Vec::new())?);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let pr_a = PrBuilder::open(55, 'a', "2026-12-16T08:00:00Z").build()?;
    let pr_b = PrBuilder::open(55, 'b', "2026-12-16T11:02:00Z").build()?;
    let pr_closed = PrBuilder::open(55, 'b', "2026-12-16T14:04:00Z")
        .state(PullRequestState::Merged)
        .build()?;
    let short = BlockedConfig::from_secs(3600)?;
    let normal = BlockedConfig::default();

    let key = WorkKey::PullRequest(pr_a.key());
    for (at, pr, config, stalled) in [
        ("2026-12-16T08:00:00Z", pr_a.clone(), short, false),
        ("2026-12-16T09:00:00Z", pr_a.clone(), short, true),
        ("2026-12-16T09:30:00Z", pr_a.clone(), short, true),
        ("2026-12-16T09:32:00Z", pr_a.clone(), normal, false),
        ("2026-12-16T11:00:00Z", pr_a, normal, true),
        ("2026-12-16T11:02:00Z", pr_b.clone(), normal, false),
        ("2026-12-16T14:02:00Z", pr_b, normal, true),
        ("2026-12-16T14:04:00Z", pr_closed, normal, false),
    ] {
        let report = run_pass_with_blocked_config(
            &store,
            ts(at)?,
            &herdr,
            &StubAdapter::new(adapter_result(ts(at)?, vec![pr], Vec::new())?),
            &codexbar,
            &dispatcher,
            config,
        )?;
        assert_eq!(report.counters.wakeups, 0);
        assert!(report.pending_decisions.is_empty());
        assert_eq!(diagnostic_stall(&store, &key)?.is_some(), stalled, "{at}");
    }
    let persisted = store.load_state()?.ok_or("expected state")?;
    assert!(persisted.decisions().is_empty());
    assert!(persisted.history().is_empty());
    assert!(dispatcher.batches().is_empty());
    Ok(())
}

#[test]
fn progress_resets_the_pr_inactivity_diagnostic() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("progress-then-restall")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T09:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let cfg = BlockedConfig::default();

    let pr_a = PrBuilder::open(55, 'a', "2026-12-16T09:00:00Z").build()?;
    let pr_b = PrBuilder::open(55, 'b', "2026-12-16T12:15:00Z").build()?;
    let pr_a_again = PrBuilder::open(55, 'a', "2026-12-16T12:20:00Z").build()?;

    let key = WorkKey::PullRequest(pr_a.key());
    let _ = run_pr_pass(
        &store,
        clock.now()?,
        &empty_herdr,
        vec![pr_a.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;

    let p1 = run_pr_pass(
        &store,
        clock.advance(Duration::from_hours(3))?,
        &empty_herdr,
        vec![pr_a.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 0);
    let d1 = diagnostic_stall(&store, &key)?.ok_or("first diagnostic")?;

    let p2 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(10))?,
        &empty_herdr,
        vec![pr_a],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p2.counters.decisions_created, 0);
    assert_eq!(p2.counters.decisions_obsoleted, 0);
    assert!(p2.pending_decisions.is_empty());
    assert_eq!(diagnostic_stall(&store, &key)?.as_ref(), Some(&d1));

    let p3 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(5))?,
        &empty_herdr,
        vec![pr_b],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert!(p3.obsoleted_decisions.is_empty());
    assert!(diagnostic_stall(&store, &key)?.is_none());
    assert!(p3.pending_decisions.is_empty());

    let p4 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(5))?,
        &empty_herdr,
        vec![pr_a_again.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p4.counters.decisions_created, 0);

    let p5 = run_pr_pass(
        &store,
        clock.advance(Duration::from_hours(3))?,
        &empty_herdr,
        vec![pr_a_again],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p5.counters.decisions_created, 0);
    let d2 = diagnostic_stall(&store, &key)?.ok_or("second diagnostic")?;
    assert_ne!(d1, d2);
    Ok(())
}

#[test]
fn closed_pr_and_done_or_unattached_herdr_agents_obsolete_pending_and_do_not_declare_blocked()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("inactive-work")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let cfg = BlockedConfig::default();

    let active_agent = make_agent(&AgentSpec {
        terminal_id: "term_active",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Blocked,
        state_change_seq: 10,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let done_agent = make_agent(&AgentSpec {
        terminal_id: "term_done",
        pane_id: "w1:p2",
        agent_name: Some("agy"),
        status: AgentStatus::Done,
        state_change_seq: 20,
        completion_seq: Some(20),
        focused: false,
        revision: 1,
    })?;
    let shell_pane = make_agent(&AgentSpec {
        terminal_id: "term_shell",
        pane_id: "w1:p3",
        agent_name: None,
        status: AgentStatus::Unknown,
        state_change_seq: 0,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let pr_open = PrBuilder::open(9, 'a', "2026-12-16T08:00:00Z").build()?;

    let snap_active = herdr_snapshot(vec![active_agent, done_agent.clone(), shell_pane.clone()])?;
    let baseline = run_pr_pass(
        &store,
        clock.now()?,
        &snap_active,
        vec![pr_open.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;

    assert_eq!(baseline.counters.decisions_created, 1);
    let p1 = run_pr_pass(
        &store,
        clock.advance(Duration::from_hours(3))?,
        &snap_active,
        vec![pr_open],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 0);

    let finished_agent = make_agent(&AgentSpec {
        terminal_id: "term_active",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Done,
        state_change_seq: 11,
        completion_seq: Some(11),
        focused: false,
        revision: 2,
    })?;
    let snap_done = herdr_snapshot(vec![finished_agent, done_agent, shell_pane])?;
    let pr_merged = PrBuilder::open(9, 'a', "2026-12-16T11:10:00Z")
        .state(PullRequestState::Merged)
        .build()?;
    let p2 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(10))?,
        &snap_done,
        vec![pr_merged],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p2.counters.decisions_obsoleted, 1);
    assert_eq!(p2.counters.decisions_created, 0);
    assert!(p2.pending_decisions.is_empty());
    Ok(())
}

#[test]
fn degraded_scope_defers_blocked_pr_without_obsoleting_or_false_declaration()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("degraded-blocked")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let cfg = BlockedConfig::default();

    let pr1 = PrBuilder::open(1, 'a', "2026-12-16T08:00:00Z").build()?;
    let pr2 = PrBuilder::open(2, 'b', "2026-12-16T08:00:00Z").build()?;
    let key1 = WorkKey::PullRequest(pr1.key());
    let key2 = WorkKey::PullRequest(pr2.key());
    let _ = run_pr_pass(
        &store,
        clock.now()?,
        &empty_herdr,
        vec![pr1.clone(), pr2.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;

    let partial_pr1 = PartialError::new(
        PartialErrorScope::PullRequest {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(1)?,
        },
        Some(ErrorCode::parse("graphql_partial")?),
        NonEmptyText::parse("Transient error on PR #1")?,
    );

    let p1 = run_pr_pass(
        &store,
        clock.advance(Duration::from_hours(3))?,
        &empty_herdr,
        vec![pr2.clone()],
        vec![partial_pr1.clone()],
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 0);
    assert!(diagnostic_stall(&store, &key1)?.is_none());
    assert!(diagnostic_stall(&store, &key2)?.is_some());

    let p2 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(2))?,
        &empty_herdr,
        vec![pr1, pr2.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p2.counters.decisions_created, 0);
    let declared = diagnostic_stall(&store, &key1)?.ok_or("first diagnostic")?;

    let p3 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(2))?,
        &empty_herdr,
        vec![pr2],
        vec![partial_pr1],
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p3.counters.decisions_obsoleted, 0);
    assert_eq!(p3.counters.decisions_needed, 0);
    assert_eq!(diagnostic_stall(&store, &key1)?.as_ref(), Some(&declared));
    Ok(())
}

#[test]
fn dry_run_isolation_threshold_raise_and_crash_recovery_preserve_invariants()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("resilience")?;
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let pr = PrBuilder::open(12, 'a', "2026-12-16T08:00:00Z").build()?;

    let key = WorkKey::PullRequest(pr.key());
    let cfg_1h = BlockedConfig::from_secs(3600)?;
    let cfg_3h = BlockedConfig::default();

    let _ = run_pr_pass(
        &dry_store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        cfg_1h,
        &DisabledWakeupDispatcher,
    )?;
    assert!(dry_store.paths().database_file().exists());
    assert!(!live_store.paths().database_file().exists());
    let blocked_before_1h = read_blocked_state(dry_store.paths())?.ok_or("expected blocked")?;

    let p1 = run_pr_pass(
        &dry_store,
        clock.advance(Duration::from_hours(1))?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        cfg_1h,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 0);
    let d1 = diagnostic_stall(&dry_store, &key)?.ok_or("first diagnostic")?;

    {
        let RunLockAcquisition::Acquired(lock) = dry_store.try_acquire_run_lock()? else {
            return Err("expected dry lock".into());
        };
        lock.save_blocked_file(RunMode::DryRun, &blocked_before_1h)?;
        lock.release()?;
    }
    let p_recover = run_pr_pass(
        &dry_store,
        clock.advance(Duration::from_mins(1))?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        cfg_1h,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_recover.counters.decisions_created, 0);
    assert!(p_recover.pending_decisions.is_empty());
    assert_eq!(diagnostic_stall(&dry_store, &key)?.as_ref(), Some(&d1));

    let p_raised = run_pr_pass(
        &dry_store,
        clock.advance(Duration::from_mins(1))?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        cfg_3h,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_raised.counters.decisions_obsoleted, 0);
    assert!(diagnostic_stall(&dry_store, &key)?.is_none());
    assert!(p_raised.pending_decisions.is_empty());

    let p_3h = run_pr_pass(
        &dry_store,
        clock.advance(Duration::from_mins(118))?,
        &empty_herdr,
        vec![pr],
        Vec::new(),
        cfg_3h,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_3h.counters.decisions_created, 0);
    let d2 = diagnostic_stall(&dry_store, &key)?.ok_or("second diagnostic")?;
    assert_ne!(d1, d2);
    Ok(())
}
