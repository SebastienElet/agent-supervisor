mod binding;
mod decisions;
mod legacy;
mod publication;

use std::{collections::BTreeSet, path::PathBuf, time::Duration};

use agent_supervisor_domain::{AdapterResult, AgentStatus, HerdrId, NonEmptyText};
use agent_supervisor_forge::cleanup::{CleanupForgePort, GithubCleanupAdapter};
use agent_supervisor_process::{
    git::{GitRepositoryPort, SystemGitAdapter, bitbucket_repository, github_repository},
    herdr::{HerdrSnapshot, HerdrWorkspacePort, SystemHerdrWorkspaceAdapter, WorkspaceSummary},
};
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    store::{DecisionId, MachineState, RunLock, RunMode},
};

use crate::{plan::PlanPolicy, run::RunError};

pub struct CleanupConfig {
    pub timeout: Duration,
}

pub struct CleanupPorts<'a> {
    pub github: &'a dyn CleanupForgePort,
    pub herdr: &'a dyn HerdrWorkspacePort,
    pub git: &'a dyn GitRepositoryPort,
}

pub struct CleanupInputs<'a> {
    pub policy: &'a PlanPolicy,
    pub snapshot: &'a HerdrSnapshot,
    pub adapters: &'a [AdapterResult],
    pub sources: &'a [&'a dyn crate::run::AdapterSource],
}

/// Closes eligible supervisor workspaces and saves the observed result.
///
/// # Errors
/// Returns an error if the cleanup state or operator controls cannot be read or saved.
pub fn run(
    lock: &RunLock,
    state: &mut MachineState,
    config: &CleanupConfig,
    inputs: &CleanupInputs<'_>,
) -> Result<Vec<DecisionId>, RunError> {
    run_with_ports(
        lock,
        state,
        inputs,
        &CleanupPorts {
            github: &GithubCleanupAdapter {
                timeout: config.timeout,
            },
            herdr: &SystemHerdrWorkspaceAdapter {
                timeout: config.timeout,
            },
            git: &SystemGitAdapter {
                timeout: config.timeout,
            },
        },
    )
}

/// Runs workspace closure with explicit adapters.
///
/// # Errors
/// Returns an error if the cleanup state or operator controls cannot be read or saved.
pub fn run_with_ports(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
) -> Result<Vec<DecisionId>, RunError> {
    if lock.mode() == RunMode::DryRun
        || crate::control::is_paused(lock.paths()).map_err(RunError::Store)?
    {
        return Ok(Vec::new());
    }

    let candidates = collect_candidates(state);
    let pending: Vec<_> = state
        .planning()
        .session_cleanups
        .iter()
        .filter(|(_, record)| !record.closed && record.request.is_some())
        .map(|(terminal, _)| terminal.clone())
        .collect();
    if candidates.is_empty() && pending.is_empty() {
        return Ok(Vec::new());
    }
    let mut obsoleted = Vec::new();
    for terminal in pending {
        recover_close(lock, state, ports, &terminal, None)?;
    }
    for (work, terminal) in candidates {
        if crate::lifecycle::legacy_cleanup_excluded_by_pilot(&work, inputs.policy) {
            continue;
        }
        let Some(mut record) = state.planning().session_cleanups.get(&terminal).cloned() else {
            continue;
        };
        if record.closed || record.request.is_some() {
            continue;
        }
        let ignored = crate::control::ignored(lock.paths()).map_err(RunError::Store)?;
        let result = prepare(
            state,
            inputs,
            ports,
            &work,
            &terminal,
            &mut record,
            &ignored,
        );
        let (workspace, request, stale_decisions) = match result {
            Ok(ready) => ready,
            Err(reason) => {
                record.event(state.updated_at(), format!("skipped:{reason}"));
                state
                    .planning_mut()
                    .session_cleanups
                    .insert(terminal, record);
                continue;
            }
        };
        if crate::control::is_paused(lock.paths()).map_err(RunError::Store)? {
            record.event(state.updated_at(), "skipped:paused".to_owned());
            state
                .planning_mut()
                .session_cleanups
                .insert(terminal, record);
            break;
        }
        let at = state.updated_at().clone();
        for id in stale_decisions {
            state
                .mark_decision_obsolete(
                    &id,
                    at.clone(),
                    NonEmptyText::parse("Work already published or delivered")
                        .map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
            obsoleted.push(id);
        }
        record.request = Some(request);
        state
            .planning_mut()
            .session_cleanups
            .insert(terminal.clone(), record);
        lock.save_state(state).map_err(RunError::Store)?;

        if crate::control::is_paused(lock.paths()).map_err(RunError::Store)? {
            let at = state.updated_at().clone();
            if let Some(record) = state.planning_mut().session_cleanups.get_mut(&terminal) {
                record.request = None;
                record.event(&at, "skipped:paused".to_owned());
            }
            break;
        }
        let result = ports.herdr.close_workspace(&workspace);
        recover_close(lock, state, ports, &terminal, result.err().as_deref())?;
    }
    lock.save_state(state).map_err(RunError::Store)?;
    Ok(obsoleted)
}

fn collect_candidates(state: &mut MachineState) -> Vec<(String, String)> {
    let mut candidates: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| execution.submitted && execution.verified)
        .map(|(work, execution)| (work.clone(), execution.terminal_id.clone()))
        .collect();
    for (work, terminal) in &candidates {
        state
            .planning_mut()
            .session_cleanups
            .entry(terminal.clone())
            .or_insert_with(|| SessionCleanup::new(work.clone(), None));
    }
    let execution_terminals: BTreeSet<String> = state
        .planning()
        .executions
        .values()
        .map(|execution| execution.terminal_id.clone())
        .collect();
    for (terminal, record) in &state.planning().session_cleanups {
        if !record.closed
            && record.request.is_none()
            && record.retained.is_some()
            && !execution_terminals.contains(terminal)
        {
            candidates.push((record.work_id.clone(), terminal.clone()));
        }
    }
    candidates
}

fn recover_close(
    lock: &RunLock,
    state: &mut MachineState,
    ports: &CleanupPorts<'_>,
    terminal: &str,
    failure: Option<&str>,
) -> Result<(), RunError> {
    let at = state.updated_at().clone();
    let Some(record) = state.planning_mut().session_cleanups.get_mut(terminal) else {
        return Ok(());
    };
    let (Some(launch), Some(request)) = (&record.launch, &record.request) else {
        return Ok(());
    };
    match ports.herdr.list_workspaces() {
        Ok(workspaces)
            if workspaces
                .iter()
                .all(|workspace| workspace.id != launch.workspace) =>
        {
            record.closed = true;
            record.retained = None;
            record.event(&at, format!("closed:{}", request.reason));
        }
        Ok(_) => {
            record.request = None;
            let reason = failure.unwrap_or("workspace_close_unconfirmed");
            record.event(&at, format!("skipped:{reason}"));
        }
        Err(reason) => record.event(&at, format!("skipped:{reason}")),
    }
    lock.save_state(state).map_err(RunError::Store)
}

fn prepare(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    work: &str,
    terminal: &str,
    record: &mut SessionCleanup,
    ignored: &std::collections::BTreeSet<String>,
) -> Result<(HerdrId, CloseRequest, Vec<DecisionId>), String> {
    if record.work_id != work {
        return Err("workspace_ownership_unverified".to_owned());
    }
    let Some(agent) = inputs
        .snapshot
        .agents()
        .iter()
        .find(|agent| agent.terminal_id().as_str() == terminal)
    else {
        return Err("agent_unknown".to_owned());
    };
    if inputs
        .snapshot
        .is_workspace_unresolved(agent.workspace_id())
        || record.launch.as_ref().is_some_and(|launch| {
            agent.workspace_id() != &launch.workspace || agent.pane_id() != &launch.root_pane
        })
    {
        return Err("workspace_unknown".to_owned());
    }
    require_done(agent.status())?;
    let confirmed_seq =
        confirmed_completion_seq(state, record, work, terminal, agent.completion_seq())?;
    if agent.issue_key().is_some_and(|key| key.as_str() != work) && !work.starts_with("pr:") {
        return Err("work_item_changed".to_owned());
    }
    let workspaces = ports.herdr.list_workspaces()?;
    let workspace = eligible_workspace(&workspaces, agent.workspace_id(), terminal)?;
    if workspace.completion_seq != Some(confirmed_seq) {
        return Err("completion_unconfirmed".to_owned());
    }
    if workspace.pane_id.as_ref() != Some(agent.pane_id()) {
        return Err("workspace_unknown".to_owned());
    }
    let reused_launch = legacy::reused_launch(state, record, agent, workspace);
    let legacy_name = if reused_launch.is_none()
        && record
            .launch
            .as_ref()
            .is_none_or(|launch| launch.legacy_agent_name.is_some())
    {
        Some(legacy::verify_identity(state, record, terminal, workspace)?)
    } else {
        None
    };
    let checkout = verify_checkout(
        ports.git,
        inputs.policy,
        workspace,
        record,
        reused_launch,
        legacy_name,
    )?;
    let head = ports.git.head(&checkout)?;
    let (request, stale_decisions) =
        publication::completion(state, inputs, ports.github, record, agent, ignored, &head)?;
    if ports.git.head(&checkout)? != head {
        return Err("checkout_head_changed".to_owned());
    }
    if !ports.git.is_worktree_clean(&checkout)? {
        return Err("dirty_worktree".to_owned());
    }
    if request.merged_pull_request.is_none() && !ports.git.remote_contains(&checkout, &head)? {
        return Err("unpushed_commits".to_owned());
    }
    let fresh = ports.herdr.list_workspaces()?;
    let fresh_workspace = eligible_workspace(&fresh, &workspace.id, terminal)?;
    if fresh_workspace.completion_seq != Some(confirmed_seq) {
        return Err("completion_unconfirmed".to_owned());
    }
    if fresh_workspace != workspace {
        return Err("workspace_changed".to_owned());
    }
    Ok((workspace.id.clone(), request, stale_decisions))
}

fn confirmed_completion_seq(
    state: &MachineState,
    record: &SessionCleanup,
    work: &str,
    terminal: &str,
    live_completion_seq: Option<u64>,
) -> Result<u64, String> {
    let Some(execution) = binding::bound_execution(state, record, work, terminal) else {
        return Err("workspace_ownership_unverified".to_owned());
    };
    let Some(completion) = execution
        .completion
        .filter(|completion| completion.confirmed)
    else {
        return Err("completion_unconfirmed".to_owned());
    };
    if live_completion_seq <= execution.before_completion
        || live_completion_seq != Some(completion.completion_seq)
    {
        return Err("completion_unconfirmed".to_owned());
    }
    Ok(completion.completion_seq)
}

fn verify_checkout(
    git: &dyn GitRepositoryPort,
    policy: &PlanPolicy,
    workspace: &WorkspaceSummary,
    record: &mut SessionCleanup,
    reused_launch: Option<&WorkspaceLaunch>,
    legacy_name: Option<String>,
) -> Result<PathBuf, String> {
    let checkout_path = &workspace
        .worktree
        .as_ref()
        .ok_or("not_linked_worktree")?
        .checkout_path;
    let recorded_launch = record.launch.as_ref().or(reused_launch);
    if recorded_launch.is_some_and(|launch| &launch.checkout != checkout_path) {
        return Err("checkout_changed".to_owned());
    }
    let checkout = checkout_path
        .canonicalize()
        .map_err(|_| "checkout_unavailable")?;
    let trees = git.worktrees(&checkout)?;
    let linked: Vec<_> = trees
        .iter()
        .skip(1)
        .filter(|tree| tree.path.canonicalize().ok().as_ref() == Some(&checkout))
        .collect();
    let [tree] = linked.as_slice() else {
        return Err("not_linked_worktree".to_owned());
    };
    let branch = tree
        .branch
        .as_ref()
        .filter(|_| !tree.locked)
        .ok_or("locked_or_changed_worktree")?;
    let recovered;
    let launch = if let Some(launch) = recorded_launch {
        launch
    } else {
        let (forge, repository) =
            legacy::target(policy, &record.work_id).ok_or("repository_excluded")?;
        recovered = WorkspaceLaunch {
            workspace: workspace.id.clone(),
            root_pane: workspace.pane_id.clone().ok_or("workspace_unknown")?,
            checkout: checkout_path.clone(),
            legacy_agent_name: legacy_name,
            repository,
            forge,
            branch: branch.clone(),
        };
        &recovered
    };
    if branch != &launch.branch {
        return Err("locked_or_changed_worktree".to_owned());
    }
    let origin = git.origin_url(&checkout)?;
    let repository = match launch.forge {
        agent_supervisor_domain::Forge::Github => github_repository(&origin),
        agent_supervisor_domain::Forge::Bitbucket => bitbucket_repository(&origin),
        agent_supervisor_domain::Forge::Gitlab => None,
    };
    if !repository.is_some_and(|repo| repo.eq_ignore_ascii_case(launch.repository.as_str())) {
        return Err("repository_changed".to_owned());
    }
    if record.launch.is_none() {
        record.launch = Some(launch.clone());
        record.legacy_recovery_blocked = false;
    }
    Ok(checkout)
}

fn eligible_workspace<'a>(
    workspaces: &'a [WorkspaceSummary],
    id: &HerdrId,
    terminal: &str,
) -> Result<&'a WorkspaceSummary, String> {
    let mut matching = workspaces.iter().filter(|workspace| &workspace.id == id);
    let Some(workspace) = matching.next() else {
        return Err("workspace_not_found".to_owned());
    };
    if matching.next().is_some() || workspace.tab_count != 1 || workspace.pane_count != 1 {
        return Err("workspace_contains_other_panes".to_owned());
    }
    if workspace.terminal_id.as_ref().map(HerdrId::as_str) != Some(terminal) {
        return Err("workspace_terminal_changed".to_owned());
    }
    require_done(workspace.agent_status)?;
    let tree = workspace
        .worktree
        .as_ref()
        .filter(|tree| tree.is_linked_worktree && tree.checkout_path.is_absolute())
        .ok_or("not_linked_worktree")?;
    if workspaces.iter().any(|other| {
        other.id != workspace.id
            && other.worktree.as_ref().is_some_and(|other_tree| {
                other_tree.checkout_path == tree.checkout_path
                    || other_tree
                        .checkout_path
                        .canonicalize()
                        .is_ok_and(|other_path| {
                            tree.checkout_path.canonicalize().ok().as_ref() == Some(&other_path)
                        })
            })
    }) {
        return Err("checkout_shared_with_workspace".to_owned());
    }
    Ok(workspace)
}

fn require_done(status: AgentStatus) -> Result<(), String> {
    match status {
        AgentStatus::Done | AgentStatus::Idle => Ok(()),
        AgentStatus::Working => Err("agent_working".to_owned()),
        AgentStatus::Blocked => Err("agent_blocked".to_owned()),
        AgentStatus::Unknown => Err("agent_unknown".to_owned()),
    }
}
