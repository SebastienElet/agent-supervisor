use std::{error::Error, path::PathBuf};

use agent_supervisor_domain::{NonEmptyText, PullRequest, RepositoryId, Timestamp};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::herdr::{
    ActiveWorktree, AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrId,
};
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_runtime::run::{
    BlockedTracker, HerdrSource, RunPolicies, RunReport, WakeupDispatcher, WorkKey,
    WorkObservation, read_blocked_state, run_pass_with_planning,
};
use agent_supervisor_store::clock::ManualClock;
use agent_supervisor_store::store::{DecisionId, StateStore};

use crate::runtime_support::adapter::{StaticAdapter, github_adapter};
use crate::runtime_support::codexbar::StubCodexbar;

pub(super) fn agent_for_repo(
    terminal_id: &str,
    workspace_id: &str,
    pane_id: &str,
    status: AgentStatus,
    state_change_seq: u64,
    repository: Option<&str>,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:t1"))?,
        pane_id: HerdrId::parse(pane_id)?,
        agent: Some(NonEmptyText::parse("codex")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq,
        completion_seq: None,
        issue_key: None,
        repository: repository.map(RepositoryId::parse).transpose()?,
    }))
}

pub(super) fn observe_policies(repos: &[&str]) -> Result<RunPolicies, Box<dyn Error>> {
    let mut planning = PlanPolicy::default();
    for repo in repos {
        planning.repositories.insert(
            RepositoryId::parse(*repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Observe,
                user: None,
                active_cap: None,
            },
        );
    }
    Ok(RunPolicies {
        planning,
        ..RunPolicies::default()
    })
}

pub(super) fn run_planning_pass(
    store: &StateStore,
    at: Timestamp,
    herdr: &dyn HerdrSource,
    policies: &RunPolicies,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, Box<dyn Error>> {
    let adapter = StaticAdapter::ok(github_adapter(&at, Vec::new(), Vec::new(), Vec::new())?);
    Ok(run_pass_with_planning(
        store,
        at,
        herdr,
        &[&adapter],
        &StubCodexbar::codex_eligible(),
        dispatcher,
        policies,
    )?)
}

pub(super) fn blocked_work_keys(store: &StateStore) -> Result<Vec<String>, Box<dyn Error>> {
    let blocked = read_blocked_state(store.paths())?.ok_or("expected blocked.json")?;
    Ok(blocked.works().keys().map(ToString::to_string).collect())
}

pub(super) fn diagnostic_stall(
    store: &StateStore,
    key: &WorkKey,
) -> Result<Option<DecisionId>, Box<dyn Error>> {
    Ok(read_blocked_state(store.paths())?
        .ok_or("blocked state")?
        .works()
        .get(key)
        .and_then(|work| work.declared_decision_id.clone()))
}

pub(super) fn observe_combined_none(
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

pub(super) fn active_worktree(
    workspace_id: &str,
    checkout_path: impl Into<PathBuf>,
    repo_root: Option<PathBuf>,
    status: AgentStatus,
    repository: Option<&str>,
) -> Result<ActiveWorktree, Box<dyn Error>> {
    Ok(ActiveWorktree {
        workspace_id: HerdrId::parse(workspace_id)?,
        checkout_path: checkout_path.into(),
        repo_root,
        agent_status: status,
        repository: repository.map(RepositoryId::parse).transpose()?,
        issue_key: None,
    })
}

pub(super) fn save_state(
    store: &StateStore,
    state: &agent_supervisor_store::store::MachineState,
) -> Result<(), Box<dyn Error>> {
    let agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) =
        store.try_acquire_run_lock()?
    else {
        return Err("lock busy".into());
    };
    lock.save_state(state)?;
    lock.release()?;
    Ok(())
}

pub(super) fn run_scoped_herdr_pass(
    store: &StateStore,
    at: Timestamp,
    agents: Vec<AgentSnapshot>,
    worktrees: Vec<ActiveWorktree>,
    blocked_scope: agent_supervisor_runtime::run::BlockedScope,
) -> Result<RunReport, Box<dyn Error>> {
    let herdr = crate::runtime_support::herdr::StaticHerdr::from_snapshot(
        crate::runtime_support::herdr::herdr_snapshot(agents)?,
    )
    .with_worktrees(worktrees);
    let policies = RunPolicies {
        blocked_scope,
        ..RunPolicies::default()
    };
    run_planning_pass(
        store,
        at,
        &herdr,
        &policies,
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
    )
}
