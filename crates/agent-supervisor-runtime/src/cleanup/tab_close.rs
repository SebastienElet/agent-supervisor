mod evidence;
mod human;
mod worktree;

use std::collections::BTreeSet;

use agent_supervisor_domain::{AgentStatus, RepositoryId, Timestamp};
use agent_supervisor_forge::tab_close::{SystemTabCloseForgeAdapter, TabCloseForgePort};
use agent_supervisor_process::{
    git::{GitRepositoryPort, SystemGitAdapter},
    herdr::{
        AgentSnapshot, HerdrSnapshot, HerdrWorkspacePort, SystemHerdrWorkspaceAdapter,
        WorkspaceSummary,
    },
};
use agent_supervisor_store::{
    cleanup::TabCloseRecord,
    planning::Execution,
    store::{DecisionId, MachineState, RunLock, RunMode},
};

use super::CleanupConfig;
use crate::{plan::PlanPolicy, run::RunError};

#[derive(Clone, Copy)]
pub struct TabClosePorts<'a> {
    pub herdr: &'a dyn HerdrWorkspacePort,
    pub git: &'a dyn GitRepositoryPort,
    pub forge: &'a dyn TabCloseForgePort,
}

#[derive(Debug, Clone)]
struct CandidateSession {
    work_id: String,
    decision_id: String,
    terminal_id: String,
    verified: bool,
}

/// Closes finished supervisor-launched Herdr workspaces without removing worktrees or branches.
///
/// # Errors
/// Returns [`RunError`] if reading pause/ignore markers or persisting state fails.
pub fn close_finished_tabs(
    lock: &RunLock,
    state: &mut MachineState,
    herdr_snapshot: &HerdrSnapshot,
    policy: &PlanPolicy,
    config: &CleanupConfig,
    obsoleted_pr_executions: &[(String, Execution)],
) -> Result<(), RunError> {
    let herdr = SystemHerdrWorkspaceAdapter {
        timeout: config.timeout,
    };
    let git = SystemGitAdapter {
        timeout: config.timeout,
    };
    let forge = SystemTabCloseForgeAdapter {
        timeout: config.timeout,
        bkt_context: config.bkt_context.clone(),
        linear_workspace: config.linear_workspace.clone(),
    };
    close_finished_tabs_with_ports(
        lock,
        state,
        herdr_snapshot,
        policy,
        config,
        obsoleted_pr_executions,
        TabClosePorts {
            herdr: &herdr,
            git: &git,
            forge: &forge,
        },
    )
}

/// Closes finished supervisor-launched Herdr workspaces using explicit adapters.
///
/// # Errors
/// Returns [`RunError`] if reading pause/ignore markers or persisting state fails.
pub fn close_finished_tabs_with_ports(
    lock: &RunLock,
    state: &mut MachineState,
    herdr_snapshot: &HerdrSnapshot,
    policy: &PlanPolicy,
    config: &CleanupConfig,
    obsoleted_pr_executions: &[(String, Execution)],
    ports: TabClosePorts<'_>,
) -> Result<(), RunError> {
    if state.mode() == RunMode::DryRun
        || crate::control::is_paused(lock.paths()).map_err(RunError::Store)?
    {
        return Ok(());
    }
    let candidates = collect_candidates(state, herdr_snapshot, obsoleted_pr_executions);
    if candidates.is_empty() {
        return Ok(());
    }
    let ignored_keys = crate::control::ignored(lock.paths()).map_err(RunError::Store)?;
    let now = state.updated_at().clone();
    let mut cached_workspaces: Option<Result<Vec<WorkspaceSummary>, String>> = None;
    let mut dirty = false;

    for candidate in candidates {
        let Some(agent) = herdr_snapshot
            .agents()
            .iter()
            .find(|agent| agent.terminal_id().as_str() == candidate.terminal_id)
        else {
            continue;
        };
        if state.tab_closes().iter().any(|record| {
            record.closed
                && record.work_id == candidate.work_id
                && record.decision_id == candidate.decision_id
                && record.terminal_id == candidate.terminal_id
        }) {
            continue;
        }
        let outcome = evaluate_and_close(
            state,
            herdr_snapshot,
            policy,
            config,
            ports,
            &ignored_keys,
            &candidate,
            agent,
            &mut cached_workspaces,
        );
        match outcome {
            Ok(closed) => {
                record_outcome(
                    state,
                    &candidate,
                    Some(closed.workspace_id),
                    Some(closed.repository),
                    true,
                    &now,
                    &format!("workspace_closed:{}", closed.reason),
                );
                human::finalize_closed_session(
                    state,
                    &candidate.work_id,
                    &candidate.decision_id,
                    &candidate.terminal_id,
                    &now,
                )?;
                lock.save_state(state).map_err(RunError::Store)?;
                dirty = false;
            }
            Err(skip) => {
                if record_outcome(
                    state,
                    &candidate,
                    skip.workspace_id,
                    skip.repository,
                    false,
                    &now,
                    &format!("skipped:{}", skip.reason),
                ) {
                    dirty = true;
                }
            }
        }
    }

    if dirty {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(())
}

fn collect_candidates(
    state: &MachineState,
    herdr_snapshot: &HerdrSnapshot,
    obsoleted_pr_executions: &[(String, Execution)],
) -> Vec<CandidateSession> {
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();
    let live_terminals: BTreeSet<&str> = herdr_snapshot
        .agents()
        .iter()
        .map(|agent| agent.terminal_id().as_str())
        .collect();

    for (work_id, execution) in state
        .planning()
        .executions
        .iter()
        .map(|(w, e)| (w.as_str(), e))
        .chain(obsoleted_pr_executions.iter().map(|(w, e)| (w.as_str(), e)))
    {
        if !execution.submitted || !live_terminals.contains(execution.terminal_id.as_str()) {
            continue;
        }
        let key = (
            work_id.to_owned(),
            execution.decision_id.clone(),
            execution.terminal_id.clone(),
        );
        if seen.insert(key.clone()) {
            candidates.push(CandidateSession {
                work_id: key.0,
                decision_id: key.1,
                terminal_id: key.2,
                verified: execution.verified,
            });
        }
    }

    for record in state.tab_closes() {
        if record.closed || !live_terminals.contains(record.terminal_id.as_str()) {
            continue;
        }
        let key = (
            record.work_id.clone(),
            record.decision_id.clone(),
            record.terminal_id.clone(),
        );
        if seen.insert(key.clone()) {
            candidates.push(CandidateSession {
                work_id: key.0,
                decision_id: key.1,
                terminal_id: key.2,
                verified: true,
            });
        }
    }

    candidates
}

const fn status_skip_reason(status: AgentStatus) -> Option<&'static str> {
    match status {
        AgentStatus::Done => None,
        AgentStatus::Working => Some("agent_working"),
        AgentStatus::Blocked => Some("agent_blocked"),
        AgentStatus::Unknown => Some("agent_unknown"),
        AgentStatus::Idle => Some("agent_idle"),
    }
}

struct ClosedWorkspace {
    reason: &'static str,
    workspace_id: String,
    repository: RepositoryId,
}

pub(super) struct SkipClose {
    reason: String,
    workspace_id: Option<String>,
    repository: Option<RepositoryId>,
}

impl SkipClose {
    pub(super) fn new(
        reason: impl Into<String>,
        workspace_id: &str,
        repository: Option<RepositoryId>,
    ) -> Self {
        Self {
            reason: reason.into(),
            workspace_id: Some(workspace_id.to_owned()),
            repository,
        }
    }
}

fn verify_agent_ready(
    state: &MachineState,
    herdr_snapshot: &HerdrSnapshot,
    config: &CleanupConfig,
    ignored_keys: &BTreeSet<String>,
    candidate: &CandidateSession,
    agent: &AgentSnapshot,
    workspace_id: &str,
) -> Result<(), SkipClose> {
    if herdr_snapshot.is_workspace_unresolved(agent.workspace_id()) {
        return Err(SkipClose::new("workspace_unknown", workspace_id, None));
    }
    if let Some(reason) = status_skip_reason(agent.status()) {
        return Err(SkipClose::new(reason, workspace_id, None));
    }
    if !candidate.verified {
        return Err(SkipClose::new("execution_unverified", workspace_id, None));
    }
    if herdr_snapshot.agents().iter().any(|other| {
        other.workspace_id() == agent.workspace_id() && other.terminal_id() != agent.terminal_id()
    }) {
        return Err(SkipClose::new(
            "multiple_agents_in_workspace",
            workspace_id,
            None,
        ));
    }
    if is_excluded_work(state, config, ignored_keys, candidate) {
        return Err(SkipClose::new("excluded_item", workspace_id, None));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "tab-close evaluation combines state, Herdr snapshot, policy, config, ports and workspace cache"
)]
fn evaluate_and_close(
    state: &MachineState,
    herdr_snapshot: &HerdrSnapshot,
    policy: &PlanPolicy,
    config: &CleanupConfig,
    ports: TabClosePorts<'_>,
    ignored_keys: &BTreeSet<String>,
    candidate: &CandidateSession,
    agent: &AgentSnapshot,
    cached_workspaces: &mut Option<Result<Vec<WorkspaceSummary>, String>>,
) -> Result<ClosedWorkspace, SkipClose> {
    let workspace_id = agent.workspace_id().to_string();
    verify_agent_ready(
        state,
        herdr_snapshot,
        config,
        ignored_keys,
        candidate,
        agent,
        &workspace_id,
    )?;

    let workspaces = match cached_workspaces
        .get_or_insert_with(|| ports.herdr.list_workspaces())
        .as_ref()
    {
        Ok(list) => list,
        Err(reason) => return Err(SkipClose::new(reason.clone(), &workspace_id, None)),
    };
    let Some(workspace) = workspaces
        .iter()
        .find(|workspace| workspace.id == *agent.workspace_id())
    else {
        return Err(SkipClose::new("workspace_not_found", &workspace_id, None));
    };
    if let Some(reason) = status_skip_reason(workspace.agent_status) {
        return Err(SkipClose::new(reason, &workspace_id, None));
    }
    let worktree = worktree::inspect_worktree(
        workspace,
        &workspace_id,
        ports.git,
        policy,
        state,
        &candidate.work_id,
    )?;
    if !ports
        .git
        .is_worktree_clean(&worktree.path)
        .map_err(|reason| SkipClose::new(reason, &workspace_id, Some(worktree.repo.clone())))?
    {
        return Err(SkipClose::new(
            "dirty_worktree",
            &workspace_id,
            Some(worktree.repo),
        ));
    }
    let local_head = ports
        .git
        .head_commit(&worktree.path)
        .map_err(|reason| SkipClose::new(reason, &workspace_id, Some(worktree.repo.clone())))?;
    let work_evidence = evidence::resolve_work_evidence(
        state,
        policy,
        config,
        ports.forge,
        &evidence::WorkLookup {
            work_id: &candidate.work_id,
            forge: worktree.forge,
            repo: &worktree.repo,
            branch: worktree.branch.as_deref(),
            local_head: &local_head,
        },
    )
    .map_err(|reason| SkipClose::new(reason, &workspace_id, Some(worktree.repo.clone())))?;

    let pushed = work_evidence.merged_pr_head.as_deref() == Some(local_head.as_str())
        || ports
            .git
            .is_contained_in_remote_tracking(&worktree.path, &local_head)
            .map_err(|reason| SkipClose::new(reason, &workspace_id, Some(worktree.repo.clone())))?;
    if !pushed {
        return Err(SkipClose::new(
            "unpushed_commits",
            &workspace_id,
            Some(worktree.repo),
        ));
    }
    if human::has_unpreserved_human_decision(
        state,
        &candidate.work_id,
        &candidate.decision_id,
        &candidate.terminal_id,
    ) {
        return Err(SkipClose::new(
            "pending_human_decision",
            &workspace_id,
            Some(worktree.repo),
        ));
    }
    ports
        .herdr
        .close_workspace(&workspace_id)
        .map_err(|reason| SkipClose::new(reason, &workspace_id, Some(worktree.repo.clone())))?;
    Ok(ClosedWorkspace {
        reason: work_evidence.close_reason,
        workspace_id,
        repository: worktree.repo,
    })
}

fn is_excluded_work(
    state: &MachineState,
    config: &CleanupConfig,
    ignored_keys: &BTreeSet<String>,
    candidate: &CandidateSession,
) -> bool {
    if state.planning().ignored_work.contains(&candidate.work_id) {
        return true;
    }
    if config
        .exclude_tickets
        .iter()
        .any(|ticket| ticket.eq_ignore_ascii_case(&candidate.work_id))
    {
        return true;
    }
    DecisionId::parse(&candidate.decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))
        .is_some_and(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| ignored_keys.contains(&crate::control::work_key(event)))
        })
}

fn record_outcome(
    state: &mut MachineState,
    candidate: &CandidateSession,
    workspace_id: Option<String>,
    repository: Option<RepositoryId>,
    closed: bool,
    now: &Timestamp,
    outcome: &str,
) -> bool {
    if let Some(existing) = state.tab_closes_mut().iter_mut().find(|record| {
        record.work_id == candidate.work_id
            && record.decision_id == candidate.decision_id
            && record.terminal_id == candidate.terminal_id
    }) {
        let before_events = existing.events.len();
        let before_closed = existing.closed;
        if workspace_id.is_some() {
            existing.workspace_id = workspace_id;
        }
        if repository.is_some() {
            existing.repository = repository;
        }
        existing.closed |= closed;
        existing.event(now, outcome);
        return existing.events.len() != before_events || existing.closed != before_closed;
    }
    let mut record = TabCloseRecord {
        work_id: candidate.work_id.clone(),
        decision_id: candidate.decision_id.clone(),
        terminal_id: candidate.terminal_id.clone(),
        workspace_id,
        repository,
        closed,
        events: Vec::new(),
    };
    record.event(now, outcome);
    state.tab_closes_mut().push(record);
    true
}
