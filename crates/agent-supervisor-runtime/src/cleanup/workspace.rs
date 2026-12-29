use std::path::PathBuf;

use agent_supervisor_domain::{AgentStatus, HerdrId};
use agent_supervisor_process::{
    git::{GitRepositoryPort, bitbucket_repository, github_repository},
    herdr::WorkspaceSummary,
};
use agent_supervisor_store::cleanup::{SessionCleanup, WorkspaceLaunch};

use super::legacy;
use crate::plan::PlanPolicy;

pub(super) fn verify_checkout(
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

pub(super) fn eligible_workspace<'a>(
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

pub(super) fn require_done(status: AgentStatus) -> Result<(), String> {
    match status {
        AgentStatus::Done | AgentStatus::Idle => Ok(()),
        AgentStatus::Working => Err("agent_working".to_owned()),
        AgentStatus::Blocked => Err("agent_blocked".to_owned()),
        AgentStatus::Unknown => Err("agent_unknown".to_owned()),
    }
}
