use agent_supervisor_domain::PullRequest;
use agent_supervisor_process::{
    git::{GitDispatchPort, JsonGitAdapter},
    herdr::{AgentSnapshot, HerdrCliAdapter, HerdrControlPort, HerdrSnapshot},
};
use agent_supervisor_store::store::MachineState;

use super::super::{CommandRunnerBridge, DispatchCommand, herdr};

pub(super) fn has_live_review_session<C: DispatchCommand>(
    commands: &C,
    state: &MachineState,
    pr: &PullRequest,
    work_id: &str,
    herdr: &HerdrSnapshot,
) -> bool {
    if herdr.has_unresolved_workspaces() {
        return true;
    }
    let live_agents: Vec<_> = herdr
        .agents()
        .iter()
        .filter(|agent| agent.agent().is_some())
        .collect();
    if live_agents.is_empty() {
        return false;
    }
    if tracked_live_review_session(state, work_id, &live_agents) {
        return true;
    }
    let Some(branch) = pr.source_branch() else {
        return false;
    };
    let repo_agents: Vec<_> = live_agents
        .into_iter()
        .filter(|agent| {
            agent
                .repository()
                .is_none_or(|repo| repo == pr.repository())
        })
        .collect();
    if repo_agents.is_empty() {
        return false;
    }
    let bridge = CommandRunnerBridge(commands);
    let Ok(dispatch_snapshot) = HerdrCliAdapter { commands: &bridge }.snapshot() else {
        return true;
    };
    let git = JsonGitAdapter { commands: &bridge };
    repo_agents.into_iter().any(|agent| {
        let Some(checkout) = herdr::workspace_checkout_for_terminal(
            &dispatch_snapshot,
            agent.terminal_id().as_str(),
        ) else {
            return false;
        };
        let path = checkout.to_string_lossy();
        git.repository_matches(&path, pr.forge(), pr.repository().as_str())
            .unwrap_or(false)
            && git
                .current_branch(&path)
                .is_ok_and(|current| current == branch.as_str())
    })
}

fn tracked_live_review_session(
    state: &MachineState,
    work_id: &str,
    live_agents: &[&AgentSnapshot],
) -> bool {
    if state
        .planning()
        .executions
        .get(work_id)
        .is_some_and(|exec| {
            live_agents
                .iter()
                .any(|agent| agent.terminal_id().as_str() == exec.terminal_id)
        })
    {
        return true;
    }
    if state
        .planning()
        .session_cleanups
        .iter()
        .filter(|(_, record)| record.work_id == work_id)
        .any(|(terminal, record)| {
            live_agents.iter().any(|agent| {
                agent.terminal_id().as_str() == terminal
                    || (!record.closed
                        && record
                            .launch
                            .as_ref()
                            .is_some_and(|launch| agent.workspace_id() == &launch.workspace))
            })
        })
    {
        return true;
    }
    live_agents
        .iter()
        .any(|agent| agent.issue_key().is_some_and(|key| key.as_str() == work_id))
}

pub(super) fn confirmed_review_binding(
    state: &MachineState,
    work_id: &str,
) -> Option<(String, String)> {
    if let Some(execution) = state.planning().executions.get(work_id) {
        return (execution.submitted && execution.verified && execution.is_completion_confirmed())
            .then(|| (execution.decision_id.clone(), execution.terminal_id.clone()));
    }
    state
        .planning()
        .session_cleanups
        .iter()
        .find_map(|(terminal, record)| {
            let retained = record.retained.as_ref()?;
            (!record.closed
                && record.work_id == work_id
                && retained
                    .completion
                    .as_ref()
                    .is_some_and(|completion| completion.confirmed))
            .then(|| (retained.decision_id.clone(), terminal.clone()))
        })
}

pub(super) fn resolve_review_checkout(
    state: &MachineState,
    pr: &PullRequest,
    terminal_id: &str,
    bridge: &CommandRunnerBridge<'_>,
) -> Option<(String, Option<String>)> {
    if let Some(launch) = state
        .planning()
        .session_cleanups
        .get(terminal_id)
        .and_then(|record| record.launch.as_ref())
    {
        if launch.forge != pr.forge()
            || !launch
                .repository
                .as_str()
                .eq_ignore_ascii_case(pr.repository().as_str())
            || pr
                .source_branch()
                .is_some_and(|branch| branch.as_str() != launch.branch)
        {
            return None;
        }
        return Some((
            launch.checkout.to_string_lossy().into_owned(),
            Some(launch.branch.clone()),
        ));
    }
    let snapshot = HerdrCliAdapter { commands: bridge }.snapshot().ok()?;
    let checkout = herdr::workspace_checkout_for_terminal(&snapshot, terminal_id)?;
    Some((
        checkout.to_string_lossy().into_owned(),
        pr.source_branch().map(|branch| branch.as_str().to_owned()),
    ))
}

pub(super) fn has_unconfirmed_execution(
    state: &MachineState,
    work_id: &str,
    decision_id: &str,
) -> bool {
    state
        .planning()
        .executions
        .get(work_id)
        .is_some_and(|execution| {
            execution.decision_id == decision_id && !execution.is_completion_confirmed()
        })
}
