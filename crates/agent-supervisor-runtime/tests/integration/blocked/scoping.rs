use agent_supervisor_runtime::run::preview_pass;

use super::helpers::{agent_for_repo, blocked_work_keys, observe_policies, run_planning_pass};
use super::*;

#[test]
fn unrelated_and_manual_herdr_sessions_are_ignored_by_blocked_observation()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "scope-filter")?;
    let store = tmp.store(RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);

    let agents = vec![
        agent_for_repo(
            "term_configured",
            "w1",
            "w1:p1",
            AgentStatus::Blocked,
            5,
            Some("acme/service"),
        )?,
        agent_for_repo(
            "term_other_repo",
            "w2",
            "w2:p1",
            AgentStatus::Blocked,
            5,
            Some("other/project"),
        )?,
        agent_for_repo("term_manual", "w3", "w3:p1", AgentStatus::Blocked, 5, None)?,
    ];
    let policies = observe_policies(&["acme/service"])?;
    let herdr = StaticHerdr::from_snapshot(herdr_snapshot(agents)?);
    let report = run_planning_pass(
        &store,
        clock.now()?,
        &herdr,
        &policies,
        &DisabledWakeupDispatcher,
    )?;

    assert_eq!(report.counters.decisions_created, 1);
    assert_eq!(blocked_work_keys(&store)?, vec!["herdr:term_configured"]);
    Ok(())
}

#[test]
fn no_progress_fallback_tracks_configured_and_ignores_unrelated_sessions()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "scope-fallback")?;
    let store = tmp.store(RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);

    let agents = vec![
        agent_for_repo(
            "term_cfg",
            "w1",
            "w1:p1",
            AgentStatus::Working,
            5,
            Some("acme/service"),
        )?,
        agent_for_repo(
            "term_cfg_case",
            "w2",
            "w2:p1",
            AgentStatus::Working,
            5,
            Some("ACME/Service"),
        )?,
        agent_for_repo(
            "term_other",
            "w3",
            "w3:p1",
            AgentStatus::Working,
            5,
            Some("other/repo"),
        )?,
        agent_for_repo("term_manual", "w4", "w4:p1", AgentStatus::Working, 5, None)?,
    ];
    let policies = observe_policies(&["acme/service"])?;
    let herdr = StaticHerdr::from_snapshot(herdr_snapshot(agents)?);
    let dispatcher = RecordingDispatcher::accepting();

    let baseline = run_planning_pass(&store, clock.now()?, &herdr, &policies, &dispatcher)?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert_eq!(baseline.counters.decisions_created, 0);

    let after_3h = clock.advance(DEFAULT_BLOCKED_THRESHOLD)?;
    let stalled = run_planning_pass(&store, after_3h, &herdr, &policies, &dispatcher)?;
    assert_eq!(stalled.counters.decisions_created, 2);
    assert_eq!(stalled.counters.wakeups, 0);
    assert!(dispatcher.batches().is_empty());
    assert_eq!(
        blocked_work_keys(&store)?,
        vec!["herdr:term_cfg", "herdr:term_cfg_case"]
    );
    Ok(())
}

#[test]
fn preview_pass_and_removed_repo_obsoletion_respect_blocked_scope() -> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "scope-preview-and-remove")?;
    let store = tmp.store(RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);

    let herdr = StaticHerdr::from_snapshot(herdr_snapshot(vec![
        agent_for_repo(
            "term_a",
            "w1",
            "w1:p1",
            AgentStatus::Blocked,
            5,
            Some("acme/service"),
        )?,
        agent_for_repo(
            "term_b",
            "w2",
            "w2:p1",
            AgentStatus::Blocked,
            5,
            Some("acme/web"),
        )?,
    ])?);

    let now = clock.now()?;
    let preview_adapter =
        StaticAdapter::ok(github_adapter(&now, Vec::new(), Vec::new(), Vec::new())?);
    let preview_only_a = preview_pass(
        &store,
        now.clone(),
        &herdr,
        &[&preview_adapter],
        &StubCodexbar::codex_eligible(),
        &observe_policies(&["acme/service"])?,
    )?;
    assert_eq!(preview_only_a.counters.decisions_created, 1);

    let pass1 = run_planning_pass(
        &store,
        now,
        &herdr,
        &observe_policies(&["acme/service", "acme/web"])?,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(pass1.counters.decisions_created, 2);

    let pass2 = run_planning_pass(
        &store,
        clock.advance(Duration::from_mins(5))?,
        &herdr,
        &observe_policies(&["acme/service"])?,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(pass2.counters.decisions_obsoleted, 1);
    assert_eq!(blocked_work_keys(&store)?, vec!["herdr:term_a"]);
    Ok(())
}
