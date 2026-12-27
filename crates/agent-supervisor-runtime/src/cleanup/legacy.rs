use agent_supervisor_domain::{Forge, RepositoryId};
use agent_supervisor_process::herdr::WorkspaceSummary;
use agent_supervisor_store::{cleanup::SessionCleanup, store::MachineState};

use crate::{
    plan::PlanPolicy,
    run::dispatch::{agent_name, workspace_label},
};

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
    let execution = state
        .planning()
        .executions
        .get(&record.work_id)
        .filter(|execution| execution.terminal_id == terminal)
        .ok_or("workspace_ownership_unverified")?;
    let expected = record
        .launch
        .as_ref()
        .and_then(|launch| launch.legacy_agent_name.clone())
        .unwrap_or_else(|| agent_name(&execution.decision_id));
    if workspace.agent_name.as_deref() != Some(expected.as_str()) {
        return Err("legacy_agent_name_mismatch".to_owned());
    }
    if workspace.label.as_deref() != Some(workspace_label(&record.work_id)) {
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
