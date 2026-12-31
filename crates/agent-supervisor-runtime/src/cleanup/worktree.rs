use std::{collections::BTreeSet, io, path::Path, path::PathBuf};

use agent_supervisor_domain::HerdrId;
use agent_supervisor_process::{
    git::{GitRepositoryPort, GitWorktree},
    herdr::WorkspaceSummary,
};
use agent_supervisor_store::cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch};

use super::workspace::{
    CheckoutLocation, VerifiedCheckout, checkout_location, is_missing_dot_git, paths_match,
    verify_checkout, verify_origin,
};

pub(super) struct CoreWorktreeTarget {
    pub repo_root: PathBuf,
    pub branch: String,
}

pub(super) fn verify_core_ticket_checkout(
    git: &dyn GitRepositoryPort,
    workspace: &WorkspaceSummary,
    record: &SessionCleanup,
    launch: &WorkspaceLaunch,
) -> Result<CoreWorktreeTarget, String> {
    match verify_checkout(git, workspace, record)? {
        VerifiedCheckout::Present {
            repo_root,
            path,
            branch,
        } => {
            verify_present_git_guards(git, &path, false)?;
            Ok(CoreWorktreeTarget { repo_root, branch })
        }
        VerifiedCheckout::Missing { repo_root } => Ok(CoreWorktreeTarget {
            repo_root,
            branch: launch.branch.clone(),
        }),
    }
}

pub(super) fn checkout_shared_with_live_workspace(
    workspaces: &[WorkspaceSummary],
    closed_workspace: &HerdrId,
    checkout: &Path,
) -> bool {
    workspaces.iter().any(|other| {
        other.id != *closed_workspace
            && other
                .worktree
                .as_ref()
                .is_some_and(|tree| paths_match(&tree.checkout_path, checkout))
    })
}

pub(super) fn remove_core_worktree(
    git: &dyn GitRepositoryPort,
    launch: &WorkspaceLaunch,
    request: &CloseRequest,
) -> Result<(), String> {
    let target_branch = request.branch.as_deref().unwrap_or(&launch.branch);
    let checkout = match checkout_location(&launch.checkout)? {
        CheckoutLocation::Present(checkout) => checkout,
        CheckoutLocation::Missing => {
            return prune_missing_core_worktree(git, launch, request, target_branch);
        }
    };
    let trees = match git.worktrees(&checkout) {
        Ok(trees) => trees,
        Err(_) if is_missing_dot_git(&checkout) => {
            return prune_missing_core_worktree(git, launch, request, target_branch);
        }
        Err(err) => return Err(err),
    };
    let linked: Vec<_> = trees
        .iter()
        .skip(1)
        .filter(|tree| tree.path.canonicalize().ok().as_ref() == Some(&checkout))
        .collect();
    let [tree] = linked.as_slice() else {
        if is_missing_dot_git(&checkout) {
            return prune_missing_core_worktree(git, launch, request, target_branch);
        }
        return Err("not_linked_worktree".to_owned());
    };
    if tree.locked {
        return Err("locked_or_changed_worktree".to_owned());
    }
    if tree.prunable {
        return prune_missing_core_worktree(git, launch, request, target_branch);
    }
    let Some(branch) = tree.branch.as_deref() else {
        return Err("locked_or_changed_worktree".to_owned());
    };
    let repo_root = trees
        .first()
        .map(|entry| {
            entry
                .path
                .canonicalize()
                .unwrap_or_else(|_| entry.path.clone())
        })
        .ok_or("repository_root_unavailable")?;
    verify_origin(git, &checkout, launch.forge, &launch.repository)?;
    verify_present_git_guards(git, &checkout, request.merged_pull_request.is_some())?;
    git.remove_worktree(&repo_root, &checkout)?;
    delete_unused_branch(git, &repo_root, branch)?;
    Ok(())
}

fn verify_present_git_guards(
    git: &dyn GitRepositoryPort,
    checkout: &Path,
    allow_unpushed_merged: bool,
) -> Result<(), String> {
    let head = git.head(checkout)?;
    if !git.is_worktree_clean(checkout)? {
        return Err("dirty_worktree".to_owned());
    }
    if !allow_unpushed_merged && !git.remote_contains(checkout, &head)? {
        return Err("unpushed_commits".to_owned());
    }
    if git.head(checkout)? != head {
        return Err("checkout_head_changed".to_owned());
    }
    Ok(())
}

fn prune_missing_core_worktree(
    git: &dyn GitRepositoryPort,
    launch: &WorkspaceLaunch,
    request: &CloseRequest,
    target_branch: &str,
) -> Result<(), String> {
    let repo_root = request
        .repo_root
        .as_deref()
        .filter(|path| path.is_absolute())
        .ok_or("repository_root_unavailable")?;
    let repo_root = match repo_root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Err("checkout_permission_denied".to_owned());
        }
        Err(_) => return Err("repository_root_unavailable".to_owned()),
    };
    let trees = git.worktrees(&repo_root)?;
    if trees
        .first()
        .and_then(|tree| tree.path.canonicalize().ok())
        .as_ref()
        != Some(&repo_root)
    {
        return Err("repository_root_unavailable".to_owned());
    }
    verify_origin(git, &repo_root, launch.forge, &launch.repository)?;
    if let Some(tree) = trees
        .iter()
        .skip(1)
        .find(|tree| paths_match(&tree.path, &launch.checkout))
    {
        if tree.locked || tree.branch.as_deref() != Some(target_branch) {
            return Err("locked_or_changed_worktree".to_owned());
        }
        git.prune_worktrees(&repo_root)?;
    }
    let remaining = git.worktrees(&repo_root)?;
    if !branch_in_use(&remaining, target_branch)
        && let Some(branch_head) = git.branch_head(&repo_root, target_branch)?
        && (request.merged_pull_request.is_some()
            || git.remote_contains(&repo_root, &branch_head)?)
    {
        git.delete_branch(&repo_root, target_branch)?;
    }
    Ok(())
}

fn delete_unused_branch(
    git: &dyn GitRepositoryPort,
    repo_root: &Path,
    branch: &str,
) -> Result<(), String> {
    let remaining = git.worktrees(repo_root)?;
    if !branch_in_use(&remaining, branch) {
        git.delete_branch(repo_root, branch)?;
    }
    Ok(())
}

fn branch_in_use(trees: &[GitWorktree], branch: &str) -> bool {
    let in_use: BTreeSet<&str> = trees
        .iter()
        .filter_map(|tree| tree.branch.as_deref())
        .collect();
    in_use.contains(branch)
}
