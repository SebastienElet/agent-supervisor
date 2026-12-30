use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{CommitSha, Forge, HerdrId, PartialError};
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{HerdrControlPort, PreparedWorktree, WorktreeCreateOutcome, WorktreeTarget},
};
use agent_supervisor_store::{
    cleanup::WorkspaceLaunch, planning::WorktreeCollision, store::MachineState,
};

use super::{
    checkout::{
        BaseCommitCheck, CheckoutAlignment, align_existing_checkout, ensure_base_commit_available,
        sanitize_reason_value, verify_colliding_checkout,
    },
    checkout_state::{
        WorkspaceCheckoutState, is_prunable_linked_worktree, same_path, workspace_checkout_state,
    },
    prepare::{
        missing_checkout_park_reason, record_worktree_conflict_diagnostic, worktree_collision,
    },
};
use crate::run::{
    RunError,
    dispatch::{error, recovery},
};

pub(super) enum WorktreeOpenResult {
    Prepared(PreparedWorktree),
    Skip,
    SkipWithBackoff,
    ParkForHuman {
        reason: String,
        collision: Option<WorktreeCollision>,
    },
    DeferRemoteHeadMoved(CommitSha),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManagedWorktreeRecovery {
    Removed,
    Busy,
    NotManaged,
    Failed(String),
}

pub(super) struct WorktreeRequest<'a> {
    pub cwd: &'a Path,
    pub forge: Forge,
    pub repository: &'a str,
    pub branch: &'a str,
    pub label: &'a str,
    pub pr_number: Option<u64>,
    pub base: Option<&'a CommitSha>,
    pub expected_local_head: Option<&'a CommitSha>,
    pub is_review: bool,
}

fn open_or_skip_conflict(
    is_review: bool,
    reason: String,
    collision: Option<WorktreeCollision>,
    diagnostics: &mut Vec<PartialError>,
) -> WorktreeOpenResult {
    if is_review {
        WorktreeOpenResult::ParkForHuman { reason, collision }
    } else {
        record_worktree_conflict_diagnostic(diagnostics, &reason);
        WorktreeOpenResult::SkipWithBackoff
    }
}

fn open_aligned_worktree(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    req: &WorktreeRequest<'_>,
    checkout_path: &Path,
    target: WorktreeTarget<'_>,
    diagnostics: &mut Vec<PartialError>,
) -> Result<WorktreeOpenResult, RunError> {
    if let Some(expected_head) = req.expected_local_head {
        match align_existing_checkout(
            git_port,
            checkout_path,
            req.forge,
            req.repository,
            req.branch,
            expected_head,
        ) {
            CheckoutAlignment::Aligned => {}
            CheckoutAlignment::RemoteHeadMoved(live_head) => {
                return Ok(WorktreeOpenResult::DeferRemoteHeadMoved(live_head));
            }
            CheckoutAlignment::Unalignable(reason) => {
                return Ok(WorktreeOpenResult::ParkForHuman {
                    reason,
                    collision: None,
                });
            }
        }
    }
    match herdr_port.open_worktree(req.cwd, target, req.label) {
        Ok(prepared) => Ok(WorktreeOpenResult::Prepared(prepared)),
        Err(_)
            if workspace_checkout_state(&checkout_path.to_string_lossy())
                == WorkspaceCheckoutState::Missing
                || is_prunable_linked_worktree(git_port, req.cwd, checkout_path) =>
        {
            Ok(open_or_skip_conflict(
                req.is_review,
                missing_checkout_park_reason(None, checkout_path, req.repository, req.branch),
                None,
                diagnostics,
            ))
        }
        Err(err) => Err(error(err)),
    }
}

pub(super) fn acquire_worktree(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    state: &MachineState,
    req: &WorktreeRequest<'_>,
    diagnostics: &mut Vec<PartialError>,
) -> Result<WorktreeOpenResult, RunError> {
    match git_port.worktree_path(req.cwd, req.branch) {
        Ok(Some(existing_path)) => {
            let recovery = if !req.is_review && req.expected_local_head.is_none() {
                recover_leftover_managed_worktree(
                    herdr_port,
                    git_port,
                    state,
                    req,
                    Some(&existing_path),
                )?
            } else {
                ManagedWorktreeRecovery::NotManaged
            };
            match recovery {
                ManagedWorktreeRecovery::Removed => {}
                ManagedWorktreeRecovery::Busy => return Ok(WorktreeOpenResult::Skip),
                ManagedWorktreeRecovery::Failed(reason) => {
                    return Ok(open_or_skip_conflict(
                        req.is_review,
                        reason,
                        None,
                        diagnostics,
                    ));
                }
                ManagedWorktreeRecovery::NotManaged => {
                    return open_aligned_worktree(
                        herdr_port,
                        git_port,
                        req,
                        &existing_path,
                        WorktreeTarget::Branch(req.branch),
                        diagnostics,
                    );
                }
            }
        }
        Err(_) => {
            return herdr_port
                .open_worktree(req.cwd, WorktreeTarget::Branch(req.branch), req.label)
                .map(WorktreeOpenResult::Prepared)
                .map_err(error);
        }
        Ok(None) => {}
    }
    if let Some(base_sha) = req.base
        && let BaseCommitCheck::Unavailable(reason) = ensure_base_commit_available(
            git_port,
            req.cwd,
            req.forge,
            req.repository,
            req.branch,
            req.pr_number,
            base_sha,
        )
    {
        return Ok(WorktreeOpenResult::ParkForHuman {
            reason,
            collision: None,
        });
    }
    match herdr_port
        .create_worktree(
            req.cwd,
            req.branch,
            req.label,
            req.base.map(CommitSha::as_str),
        )
        .map_err(error)?
    {
        WorktreeCreateOutcome::Created(prepared) => Ok(WorktreeOpenResult::Prepared(prepared)),
        WorktreeCreateOutcome::AlreadyExists {
            checkout_path,
            failure,
        } => handle_existing_worktree(
            herdr_port,
            git_port,
            state,
            req,
            checkout_path,
            failure,
            diagnostics,
        ),
    }
}

fn handle_existing_worktree(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    state: &MachineState,
    req: &WorktreeRequest<'_>,
    checkout_path: Option<PathBuf>,
    failure: String,
    diagnostics: &mut Vec<PartialError>,
) -> Result<WorktreeOpenResult, RunError> {
    if !req.is_review {
        match recover_leftover_managed_worktree(
            herdr_port,
            git_port,
            state,
            req,
            checkout_path.as_deref(),
        )? {
            ManagedWorktreeRecovery::Removed => {
                return match herdr_port
                    .create_worktree(
                        req.cwd,
                        req.branch,
                        req.label,
                        req.base.map(CommitSha::as_str),
                    )
                    .map_err(error)?
                {
                    WorktreeCreateOutcome::Created(prepared) => {
                        Ok(WorktreeOpenResult::Prepared(prepared))
                    }
                    WorktreeCreateOutcome::AlreadyExists { failure, .. } => Err(error(failure)),
                };
            }
            ManagedWorktreeRecovery::Busy => return Ok(WorktreeOpenResult::Skip),
            ManagedWorktreeRecovery::Failed(reason) => {
                return Ok(open_or_skip_conflict(
                    req.is_review,
                    reason,
                    None,
                    diagnostics,
                ));
            }
            ManagedWorktreeRecovery::NotManaged => {}
        }
    }
    let Some(path) = checkout_path else {
        return match git_port.worktree_path(req.cwd, req.branch) {
            Ok(Some(existing_path)) => open_aligned_worktree(
                herdr_port,
                git_port,
                req,
                &existing_path,
                WorktreeTarget::Branch(req.branch),
                diagnostics,
            ),
            _ => Err(error(failure)),
        };
    };
    if workspace_checkout_state(&path.to_string_lossy()) == WorkspaceCheckoutState::Missing {
        return Ok(open_or_skip_conflict(
            req.is_review,
            missing_checkout_park_reason(None, &path, req.repository, req.branch),
            None,
            diagnostics,
        ));
    }
    if let Err(reason) =
        verify_colliding_checkout(git_port, &path, req.forge, req.repository, req.branch)
    {
        return Ok(open_or_skip_conflict(
            req.is_review,
            reason,
            worktree_collision(&path, req.forge, req.repository, req.branch),
            diagnostics,
        ));
    }
    open_aligned_worktree(
        herdr_port,
        git_port,
        req,
        &path,
        WorktreeTarget::Path(&path),
        diagnostics,
    )
}

fn recover_leftover_managed_worktree(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    state: &MachineState,
    req: &WorktreeRequest<'_>,
    blocking_path: Option<&Path>,
) -> Result<ManagedWorktreeRecovery, RunError> {
    let trees = git_port.list_worktrees(req.cwd).map_err(error)?;
    let Some(primary) = trees.first() else {
        return Ok(ManagedWorktreeRecovery::NotManaged);
    };

    let Some(path) = blocking_path else {
        return Ok(recover_orphaned_managed_branch(
            git_port,
            state,
            req.cwd,
            req.forge,
            req.repository,
            req.branch,
            &trees,
        ));
    };

    if !path.is_absolute() || same_path(path, req.cwd) || same_path(path, &primary.path) {
        return Ok(ManagedWorktreeRecovery::NotManaged);
    }
    let Some(linked_tree) = trees
        .iter()
        .skip(1)
        .find(|tree| same_path(&tree.path, path))
    else {
        return Ok(ManagedWorktreeRecovery::NotManaged);
    };
    let Some(managed_launch) = find_managed_launch(state, req.forge, req.repository, path) else {
        return Ok(ManagedWorktreeRecovery::NotManaged);
    };

    let snapshot = herdr_port.snapshot().map_err(error)?;
    let matching_workspace_ids: Vec<&str> = snapshot
        .workspaces
        .iter()
        .filter_map(|workspace| {
            let ws_path = workspace.checkout_path.as_deref()?;
            same_path(Path::new(ws_path), path)
                .then_some(workspace.workspace_id.as_deref())
                .flatten()
        })
        .collect();
    if has_working_agent(&snapshot, &matching_workspace_ids) {
        return Ok(ManagedWorktreeRecovery::Busy);
    }
    for ws_id in matching_workspace_ids {
        if let Ok(id) = HerdrId::parse(ws_id) {
            let _ = herdr_port.close_workspace(&id);
        }
    }

    if let Err(err) = git_port.remove_worktree(req.cwd, &linked_tree.path) {
        return Ok(recovery_failed(
            "remove leftover worktree",
            &linked_tree.path.to_string_lossy(),
            req.repository,
            &err,
        ));
    }

    let remaining = git_port.list_worktrees(req.cwd).map_err(error)?;
    let in_use_branches: BTreeSet<&str> = remaining
        .iter()
        .filter_map(|tree| tree.branch.as_deref())
        .collect();
    let mut branches_to_delete = BTreeSet::new();
    if let Some(current_branch) = linked_tree.branch.as_deref() {
        branches_to_delete.insert(current_branch);
    }
    branches_to_delete.insert(managed_launch.branch.as_str());
    if managed_launch.branch == req.branch {
        branches_to_delete.insert(req.branch);
    }
    for branch in branches_to_delete {
        if !in_use_branches.contains(branch)
            && let Err(err) = git_port.delete_branch(req.cwd, branch)
        {
            return Ok(recovery_failed(
                "delete leftover branch",
                branch,
                req.repository,
                &err,
            ));
        }
    }
    Ok(ManagedWorktreeRecovery::Removed)
}

fn recovery_failed(
    action: &str,
    subject: &str,
    repository: &str,
    err: &str,
) -> ManagedWorktreeRecovery {
    ManagedWorktreeRecovery::Failed(format!(
        "{}failed to {action} '{}' for {repository}: {}",
        recovery::WORKTREE_DISPATCH_CONFLICT_PREFIX,
        sanitize_reason_value(subject),
        sanitize_reason_value(err),
    ))
}

fn recover_orphaned_managed_branch(
    git_port: &dyn GitDispatchPort,
    state: &MachineState,
    cwd: &Path,
    forge: Forge,
    repository: &str,
    target_branch: &str,
    trees: &[agent_supervisor_process::git::GitWorktree],
) -> ManagedWorktreeRecovery {
    if trees
        .iter()
        .any(|tree| tree.branch.as_deref() == Some(target_branch))
    {
        return ManagedWorktreeRecovery::NotManaged;
    }
    let managed_branch = state.planning().session_cleanups.values().any(|record| {
        record.launch.as_ref().is_some_and(|launch| {
            launch.forge == forge
                && launch.repository.as_str().eq_ignore_ascii_case(repository)
                && launch.branch == target_branch
        })
    });
    if !managed_branch {
        return ManagedWorktreeRecovery::NotManaged;
    }
    if let Err(err) = git_port.delete_branch(cwd, target_branch) {
        return recovery_failed("delete leftover branch", target_branch, repository, &err);
    }
    ManagedWorktreeRecovery::Removed
}

fn find_managed_launch<'a>(
    state: &'a MachineState,
    forge: Forge,
    repository: &str,
    path: &Path,
) -> Option<&'a WorkspaceLaunch> {
    state
        .planning()
        .session_cleanups
        .values()
        .find_map(|record| {
            let launch = record.launch.as_ref()?;
            (launch.forge == forge
                && launch.repository.as_str().eq_ignore_ascii_case(repository)
                && same_path(&launch.checkout, path))
            .then_some(launch)
        })
}

fn has_working_agent(
    snapshot: &agent_supervisor_process::herdr::DispatchSnapshot,
    workspace_ids: &[&str],
) -> bool {
    if workspace_ids.is_empty() {
        return false;
    }
    let terminals: BTreeSet<&str> = snapshot
        .panes
        .iter()
        .filter(|pane| {
            pane.workspace_id
                .as_deref()
                .is_some_and(|id| workspace_ids.contains(&id))
        })
        .filter_map(|pane| pane.terminal_id.as_deref())
        .collect();
    snapshot
        .agents
        .iter()
        .any(|agent| terminals.contains(agent.terminal_id.as_str()) && agent.status == "working")
}
