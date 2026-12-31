use std::{
    fs, io,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{AgentStatus, CommitSha, Forge, HerdrId, RepositoryId};
use agent_supervisor_process::{
    git::{GitRepositoryPort, bitbucket_repository, github_repository},
    herdr::{AgentSnapshot, HerdrWorkspacePort, WorkspaceSummary},
};
use agent_supervisor_store::cleanup::{SessionCleanup, WorkspaceLaunch};

#[derive(Clone, Copy)]
pub(super) struct PresentCheckout<'a> {
    pub path: &'a Path,
    pub branch: &'a str,
    pub head: &'a CommitSha,
}

pub(super) enum VerifiedCheckout {
    Present {
        repo_root: PathBuf,
        path: PathBuf,
        branch: String,
    },
    Missing {
        repo_root: PathBuf,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CheckoutLocation {
    Present(PathBuf),
    Missing,
}

pub(super) fn verify_checkout(
    git: &dyn GitRepositoryPort,
    workspace: &WorkspaceSummary,
    record: &SessionCleanup,
) -> Result<VerifiedCheckout, String> {
    let checkout_path = &workspace
        .worktree
        .as_ref()
        .ok_or("not_linked_worktree")?
        .checkout_path;
    let launch = record
        .launch
        .as_ref()
        .ok_or("workspace_ownership_unverified")?;
    if !paths_match(&launch.checkout, checkout_path) {
        return Err("checkout_changed".to_owned());
    }
    let checkout = match checkout_location(checkout_path)? {
        CheckoutLocation::Present(checkout) => checkout,
        CheckoutLocation::Missing => {
            return verify_missing_checkout(git, workspace, checkout_path, launch);
        }
    };
    let trees = match git.worktrees(&checkout) {
        Ok(trees) => trees,
        Err(_) if is_missing_dot_git(&checkout) => {
            return verify_missing_checkout(git, workspace, checkout_path, launch);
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
            return verify_missing_checkout(git, workspace, checkout_path, launch);
        }
        return Err("not_linked_worktree".to_owned());
    };
    if tree.prunable && is_missing_dot_git(&checkout) {
        return verify_missing_checkout(git, workspace, checkout_path, launch);
    }
    let branch = tree
        .branch
        .as_ref()
        .filter(|_| !tree.locked && !tree.prunable)
        .ok_or("locked_or_changed_worktree")?;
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
    Ok(VerifiedCheckout::Present {
        repo_root,
        path: checkout,
        branch: branch.clone(),
    })
}

fn verify_missing_checkout(
    git: &dyn GitRepositoryPort,
    workspace: &WorkspaceSummary,
    checkout_path: &Path,
    launch: &WorkspaceLaunch,
) -> Result<VerifiedCheckout, String> {
    if workspace.id != launch.workspace
        || workspace.pane_id.as_ref() != Some(&launch.root_pane)
        || workspace.terminal_id.is_none()
    {
        return Err("workspace_unknown".to_owned());
    }
    let repo_root = workspace
        .worktree
        .as_ref()
        .and_then(|tree| tree.repo_root.as_deref())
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
    let normalized_checkout = canonicalize_missing_path(checkout_path);
    if let Some(tree) = trees.iter().skip(1).find(|tree| {
        tree.path == *checkout_path
            || normalized_checkout.is_some()
                && canonicalize_missing_path(&tree.path) == normalized_checkout
    }) && (tree.locked || tree.branch.as_deref() != Some(launch.branch.as_str()))
    {
        return Err("locked_or_changed_worktree".to_owned());
    }
    verify_origin(git, &repo_root, launch.forge, &launch.repository)?;
    Ok(VerifiedCheckout::Missing { repo_root })
}

pub(super) fn verify_origin(
    git: &dyn GitRepositoryPort,
    path: &Path,
    forge: Forge,
    expected_repository: &RepositoryId,
) -> Result<(), String> {
    let origin = git.origin_url(path)?;
    let repository = match forge {
        Forge::Github => github_repository(&origin),
        Forge::Bitbucket => bitbucket_repository(&origin),
        Forge::Gitlab => None,
    };
    if !repository.is_some_and(|repo| repo.eq_ignore_ascii_case(expected_repository.as_str())) {
        return Err("repository_changed".to_owned());
    }
    Ok(())
}

pub(super) fn checkout_location(path: &Path) -> Result<CheckoutLocation, String> {
    classify_checkout_location(path.canonicalize(), || fs::symlink_metadata(path))
}

pub(super) fn is_missing_dot_git(checkout: &Path) -> bool {
    matches!(
        fs::symlink_metadata(checkout.join(".git")),
        Err(error) if error.kind() == io::ErrorKind::NotFound
    )
}

pub(super) fn paths_match(left: &Path, right: &Path) -> bool {
    left == right
        || match (left.canonicalize(), right.canonicalize()) {
            (Ok(l), Ok(r)) => l == r,
            _ => canonicalize_missing_path(left)
                .zip(canonicalize_missing_path(right))
                .is_some_and(|(l, r)| l == r),
        }
}

fn classify_checkout_location(
    canonical: io::Result<PathBuf>,
    metadata: impl FnOnce() -> io::Result<fs::Metadata>,
) -> Result<CheckoutLocation, String> {
    match canonical {
        Ok(path) => Ok(CheckoutLocation::Present(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => match metadata() {
            Err(meta_error) if meta_error.kind() == io::ErrorKind::NotFound => {
                Ok(CheckoutLocation::Missing)
            }
            Err(meta_error) if meta_error.kind() == io::ErrorKind::PermissionDenied => {
                Err("checkout_permission_denied".to_owned())
            }
            _ => Err("checkout_unavailable".to_owned()),
        },
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            Err("checkout_permission_denied".to_owned())
        }
        Err(_) => Err("checkout_unavailable".to_owned()),
    }
}

fn canonicalize_missing_path(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        match current.canonicalize() {
            Ok(mut resolved) => {
                for component in missing.into_iter().rev() {
                    resolved.push(component);
                }
                return Some(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = current.file_name()?;
                missing.push(name);
                current = current.parent()?;
            }
            Err(_) => return None,
        }
    }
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

pub(super) fn verified_herdr_workspace<'a>(
    workspaces: &'a [WorkspaceSummary],
    agent: &AgentSnapshot,
    terminal: &str,
    expected_completion_seq: Option<u64>,
) -> Result<&'a WorkspaceSummary, String> {
    let workspace = eligible_workspace(workspaces, agent.workspace_id(), terminal)?;
    if workspace.completion_seq != expected_completion_seq {
        return Err("completion_unconfirmed".to_owned());
    }
    if workspace.pane_id.as_ref() != Some(agent.pane_id()) {
        return Err("workspace_unknown".to_owned());
    }
    Ok(workspace)
}

pub(super) fn reverify_fresh_workspace(
    herdr: &dyn HerdrWorkspacePort,
    workspace: &WorkspaceSummary,
    terminal: &str,
    expected_completion_seq: Option<u64>,
) -> Result<(), String> {
    let fresh = herdr.list_workspaces()?;
    let fresh_workspace = eligible_workspace(&fresh, &workspace.id, terminal)?;
    if fresh_workspace.completion_seq != expected_completion_seq {
        return Err("completion_unconfirmed".to_owned());
    }
    if fresh_workspace != workspace {
        return Err("workspace_changed".to_owned());
    }
    Ok(())
}

pub(super) fn require_done(status: AgentStatus) -> Result<(), String> {
    match status {
        AgentStatus::Done | AgentStatus::Idle => Ok(()),
        AgentStatus::Working => Err("agent_working".to_owned()),
        AgentStatus::Blocked => Err("agent_blocked".to_owned()),
        AgentStatus::Unknown => Err("agent_unknown".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io, path::PathBuf};

    use super::{CheckoutLocation, classify_checkout_location};

    #[test]
    fn checkout_location_distinguishes_missing_permission_and_other_errors() -> io::Result<()> {
        assert_eq!(
            classify_checkout_location(Ok(PathBuf::from("/tmp/wt")), || Err(io::Error::other(
                "unused"
            ))),
            Ok(CheckoutLocation::Present(PathBuf::from("/tmp/wt")))
        );
        assert_eq!(
            classify_checkout_location(
                Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
                || Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
            ),
            Ok(CheckoutLocation::Missing)
        );
        assert_eq!(
            classify_checkout_location(
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                || Err(io::Error::new(io::ErrorKind::NotFound, "unused"))
            ),
            Err("checkout_permission_denied".to_owned())
        );
        assert_eq!(
            classify_checkout_location(
                Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
                || Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
            ),
            Err("checkout_permission_denied".to_owned())
        );
        assert_eq!(
            classify_checkout_location(Err(io::Error::other("io")), || Err(io::Error::new(
                io::ErrorKind::NotFound,
                "unused"
            ))),
            Err("checkout_unavailable".to_owned())
        );
        let dir = fs::metadata(".")?;
        assert_eq!(
            classify_checkout_location(
                Err(io::Error::new(io::ErrorKind::NotFound, "dangling")),
                || Ok(dir)
            ),
            Err("checkout_unavailable".to_owned())
        );
        Ok(())
    }
}
