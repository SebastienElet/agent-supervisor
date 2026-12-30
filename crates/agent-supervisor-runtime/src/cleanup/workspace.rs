use std::{
    fs, io,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{AgentStatus, CommitSha, Forge, HerdrId, RepositoryId};
use agent_supervisor_process::{
    git::{GitRepositoryPort, bitbucket_repository, github_repository},
    herdr::WorkspaceSummary,
};
use agent_supervisor_store::cleanup::{SessionCleanup, WorkspaceLaunch};

use super::legacy;
use crate::plan::PlanPolicy;

#[derive(Clone, Copy)]
pub(super) struct PresentCheckout<'a> {
    pub path: &'a Path,
    pub branch: &'a str,
    pub head: &'a CommitSha,
}

pub(super) enum VerifiedCheckout {
    Present { path: PathBuf, branch: String },
    Missing,
}

#[derive(Debug, PartialEq, Eq)]
enum CheckoutLocation {
    Present(PathBuf),
    Missing,
}

pub(super) fn verify_checkout(
    git: &dyn GitRepositoryPort,
    policy: &PlanPolicy,
    workspace: &WorkspaceSummary,
    record: &mut SessionCleanup,
    reused_launch: Option<&WorkspaceLaunch>,
    legacy_name: Option<String>,
) -> Result<VerifiedCheckout, String> {
    let checkout_path = &workspace
        .worktree
        .as_ref()
        .ok_or("not_linked_worktree")?
        .checkout_path;
    let recorded_launch = record.launch.as_ref().or(reused_launch);
    if recorded_launch.is_some_and(|launch| &launch.checkout != checkout_path) {
        return Err("checkout_changed".to_owned());
    }
    let checkout = match checkout_location(checkout_path)? {
        CheckoutLocation::Present(checkout) => checkout,
        CheckoutLocation::Missing => {
            return verify_missing_checkout(git, workspace, checkout_path, record, reused_launch);
        }
    };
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
    verify_origin(git, &checkout, launch.forge, &launch.repository)?;
    if record.launch.is_none() {
        record.launch = Some(launch.clone());
        record.legacy_recovery_blocked = false;
    }
    Ok(VerifiedCheckout::Present {
        path: checkout,
        branch: branch.clone(),
    })
}

fn verify_missing_checkout(
    git: &dyn GitRepositoryPort,
    workspace: &WorkspaceSummary,
    checkout_path: &Path,
    record: &mut SessionCleanup,
    reused_launch: Option<&WorkspaceLaunch>,
) -> Result<VerifiedCheckout, String> {
    let launch = record
        .launch
        .as_ref()
        .or(reused_launch)
        .ok_or("workspace_ownership_unverified")?;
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
    if record.launch.is_none() {
        let recovered = launch.clone();
        record.launch = Some(recovered);
        record.legacy_recovery_blocked = false;
    }
    Ok(VerifiedCheckout::Missing)
}

fn verify_origin(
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

fn checkout_location(path: &Path) -> Result<CheckoutLocation, String> {
    classify_checkout_location(path.canonicalize(), || fs::symlink_metadata(path))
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
