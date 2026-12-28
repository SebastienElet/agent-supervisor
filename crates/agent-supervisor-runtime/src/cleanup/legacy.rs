use agent_supervisor_domain::{Forge, RepositoryId};
use agent_supervisor_process::herdr::{AgentSnapshot, WorkspaceSummary};
use agent_supervisor_store::{
    cleanup::{SessionCleanup, WorkspaceLaunch},
    store::MachineState,
};

use super::binding;
use crate::{
    plan::PlanPolicy,
    run::dispatch::{agent_name, legacy_workspace_label, workspace_label},
};

pub(super) fn reused_launch<'a>(
    state: &'a MachineState,
    record: &SessionCleanup,
    agent: &AgentSnapshot,
    workspace: &WorkspaceSummary,
) -> Option<&'a WorkspaceLaunch> {
    if record.launch.is_some() || !record.legacy_recovery_blocked {
        return None;
    }
    let planning = state.planning();
    let terminal = agent.terminal_id().as_str();
    let execution = binding::bound_execution(state, record, &record.work_id, terminal)?;
    if !execution.completion.is_some_and(|completion| {
        completion.confirmed && Some(completion.completion_seq) == agent.completion_seq()
    }) {
        return None;
    }
    let mut verified = None;
    for (prior_terminal, prior) in &planning.session_cleanups {
        let Some(launch) = prior
            .launch
            .as_ref()
            .filter(|launch| launch.workspace == workspace.id)
        else {
            continue;
        };
        if prior_terminal == terminal
            || prior.work_id != record.work_id
            || prior.closed
            || prior.request.is_some()
            || launch.legacy_agent_name.is_some()
            || workspace.pane_id.as_ref() != Some(&launch.root_pane)
            || verified.is_some_and(|previous| previous != launch)
            || planning.executions.iter().any(|(work, execution)| {
                work != &record.work_id
                    && (execution.terminal_id == terminal
                        || execution.terminal_id == *prior_terminal)
            })
        {
            return None;
        }
        verified = Some(launch);
    }
    verified
}

pub(super) fn verify_identity(
    state: &MachineState,
    record: &SessionCleanup,
    terminal: &str,
    workspace: &WorkspaceSummary,
) -> Result<String, String> {
    if record.legacy_recovery_blocked {
        return Err("workspace_ownership_unverified".to_owned());
    }
    if state
        .planning()
        .executions
        .iter()
        .any(|(work, execution)| work != &record.work_id && execution.terminal_id == terminal)
    {
        return Err("legacy_terminal_claim_ambiguous".to_owned());
    }
    let execution = binding::bound_execution(state, record, &record.work_id, terminal)
        .ok_or("workspace_ownership_unverified")?;
    let expected = record
        .launch
        .as_ref()
        .and_then(|launch| launch.legacy_agent_name.clone())
        .unwrap_or_else(|| agent_name(execution.decision_id));
    if workspace.agent_name.as_deref() != Some(expected.as_str()) {
        return Err("legacy_agent_name_mismatch".to_owned());
    }
    let expected_label = workspace_label(&record.work_id);
    let legacy_label = legacy_workspace_label(&record.work_id);
    if !matches!(
        workspace.label.as_deref(),
        Some(label) if label == expected_label || label == legacy_label
    ) {
        return Err("legacy_workspace_label_mismatch".to_owned());
    }
    Ok(expected)
}

pub(super) fn target(policy: &PlanPolicy, work: &str) -> Option<(Forge, RepositoryId)> {
    if let Some(pr) = work.strip_prefix("pr:") {
        let (forge, issue) = pr.split_once(':')?;
        let (repo, _) = issue.rsplit_once('#')?;
        return configured_target(policy, RepositoryId::parse(repo).ok()?, forge.parse().ok()?);
    }
    if let Some((repo, _)) = work.rsplit_once('#') {
        return configured_target(policy, RepositoryId::parse(repo).ok()?, Forge::Github);
    }
    let repository = policy.linear_target(work)?;
    Some((
        *policy.repository_forges.get(repository)?,
        repository.clone(),
    ))
}

fn configured_target(
    policy: &PlanPolicy,
    repo: RepositoryId,
    forge: Forge,
) -> Option<(Forge, RepositoryId)> {
    (policy.repository_forges.get(&repo) == Some(&forge)).then_some((forge, repo))
}
