use super::helpers::diagnostic_stall;
use super::*;

#[test]
fn closed_pr_and_done_or_unattached_herdr_agents_obsolete_pending_and_do_not_declare_blocked()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "inactive-work")?;
    let store = tmp.store(RunMode::DryRun);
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
    let pr_open = open_pr(9, 'a', "2026-12-16T08:00:00Z")?.build()?;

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
    let pr_merged = open_pr(9, 'a', "2026-12-16T11:10:00Z")?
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
    let tmp = TempRoot::new("blocked", "degraded-blocked")?;
    let store = tmp.store(RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let cfg = BlockedConfig::default();

    let pr1 = open_pr(1, 'a', "2026-12-16T08:00:00Z")?.build()?;
    let pr2 = open_pr(2, 'b', "2026-12-16T08:00:00Z")?.build()?;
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
