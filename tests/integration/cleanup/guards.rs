use agent_supervisor_domain::Forge;
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_runtime::control;
use agent_supervisor_store::store::RunMode;

use super::{
    fixture::Fixture,
    ports::{ACTOR, TestResult},
};

#[test]
fn unsafe_workspaces_are_kept_with_one_event_per_reason() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    for (status, reason) in [
        (AgentStatus::Working, "agent_working"),
        (AgentStatus::Blocked, "agent_blocked"),
        (AgentStatus::Unknown, "agent_unknown"),
    ] {
        fixture.pass(status, false, &[])?;
        assert!(fixture.outcomes()?.contains(&format!("skipped:{reason}")));
    }
    fixture.pass(AgentStatus::Done, true, &[])?;
    fixture.git.clean = false;
    fixture.pass_done()?;
    fixture.pass_done()?;
    fixture.git.clean = true;
    fixture.git.pushed = false;
    fixture.pass_done()?;
    fixture.git.pushed = true;
    fixture.git.linked = false;
    fixture.pass_done()?;
    fixture.git.linked = true;
    fixture.github_pr("OPEN", true, ACTOR)?;
    fixture.pass_done()?;
    fixture.github_pr("OPEN", false, "another-user")?;
    fixture.pass_done()?;
    assert_eq!(
        fixture.outcomes()?,
        [
            "skipped:agent_working",
            "skipped:agent_blocked",
            "skipped:agent_unknown",
            "skipped:workspace_unknown",
            "skipped:dirty_worktree",
            "skipped:unpushed_commits",
            "skipped:not_linked_worktree",
            "skipped:work_not_published_or_completed",
            "skipped:pull_request_owned_by_someone_else",
        ]
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn manual_workspaces_and_old_execution_without_workspace_provenance_are_kept() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    fixture.state.planning_mut().session_cleanups.clear();
    let execution = fixture
        .state
        .planning_mut()
        .executions
        .remove(&fixture.work)
        .ok_or("execution")?;
    fixture.pass_done()?;
    assert!(fixture.outcomes()?.is_empty());
    fixture
        .state
        .planning_mut()
        .executions
        .insert(fixture.work.clone(), execution);
    fixture.save_and_release()?;
    fixture.state = fixture.store.load_state()?.ok_or("old state")?;
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["skipped:legacy_agent_name_mismatch"]);
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn dry_run_pause_and_failed_close_keep_the_workspace() -> TestResult {
    let mut dry = Fixture::new(
        RunMode::DryRun,
        Forge::Github,
        "pr:github:example/service#1",
    )?;
    dry.github_pr("OPEN", false, ACTOR)?;
    dry.pass_done()?;
    assert!(dry.herdr.closed.borrow().is_empty());
    let mut live = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    live.github_pr("OPEN", false, ACTOR)?;
    control::set_paused(live.store.paths(), true)?;
    live.pass_done()?;
    assert!(live.herdr.closed.borrow().is_empty());
    control::set_paused(live.store.paths(), false)?;
    live.herdr.fail.set(true);
    live.pass_done()?;
    assert!(live.herdr.closed.borrow().is_empty());
    assert!(
        live.outcomes()?
            .iter()
            .any(|outcome| outcome == "skipped:workspace_close_failed")
    );
    live.herdr.fail.set(false);
    live.pass_done()?;
    live.pass_done()?;
    assert_eq!(live.herdr.closed.borrow().len(), 1);
    Ok(())
}
