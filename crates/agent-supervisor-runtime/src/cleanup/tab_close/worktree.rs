use std::path::PathBuf;

use agent_supervisor_domain::{Forge, RepositoryId};
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_process::{
    git::{GitRepositoryPort, bitbucket_repository, github_repository},
    herdr::WorkspaceSummary,
};
use agent_supervisor_store::store::MachineState;

use super::{SkipClose, evidence};
use crate::plan::PlanPolicy;

pub(super) struct VerifiedWorktree {
    pub path: PathBuf,
    pub forge: Forge,
    pub repo: RepositoryId,
    pub branch: Option<String>,
}

pub(super) fn inspect_worktree(
    workspace: &WorkspaceSummary,
    workspace_id: &str,
    git: &dyn GitRepositoryPort,
    policy: &PlanPolicy,
    state: &MachineState,
    work_id: &str,
) -> Result<VerifiedWorktree, SkipClose> {
    let Some(worktree) = workspace.worktree.as_ref() else {
        return Err(SkipClose::new("not_linked_worktree", workspace_id, None));
    };
    if !worktree.is_linked_worktree || !worktree.checkout_path.is_absolute() {
        return Err(SkipClose::new("not_linked_worktree", workspace_id, None));
    }
    let Ok(path) = worktree.checkout_path.canonicalize() else {
        return Err(SkipClose::new("checkout_unavailable", workspace_id, None));
    };
    let trees = git
        .worktrees(&path)
        .map_err(|reason| SkipClose::new(reason, workspace_id, None))?;
    let Some(tree) = trees
        .iter()
        .find(|tree| tree.path.canonicalize().ok().as_ref() == Some(&path))
    else {
        return Err(SkipClose::new("not_linked_worktree", workspace_id, None));
    };
    let Some(root) = trees
        .first()
        .and_then(|first| first.path.canonicalize().ok())
    else {
        return Err(SkipClose::new(
            "primary_checkout_unavailable",
            workspace_id,
            None,
        ));
    };
    if root == path {
        return Err(SkipClose::new("primary_checkout", workspace_id, None));
    }
    let checkout_common = git
        .git_common_dir(&path)
        .map_err(|reason| SkipClose::new(reason, workspace_id, None))?;
    let root_common = git
        .git_common_dir(&root)
        .map_err(|reason| SkipClose::new(reason, workspace_id, None))?;
    if checkout_common != root_common {
        return Err(SkipClose::new("foreign_checkout", workspace_id, None));
    }
    let origin = git
        .origin_url(&path)
        .map_err(|reason| SkipClose::new(reason, workspace_id, None))?;
    let Some((forge, repo)) = parse_origin_repository(&origin) else {
        return Err(SkipClose::new("unsupported_repository", workspace_id, None));
    };
    if let Some(expected) = evidence::expected_repository(work_id, policy, state)
        && !expected.as_str().eq_ignore_ascii_case(repo.as_str())
    {
        return Err(SkipClose::new(
            "repository_mismatch",
            workspace_id,
            Some(repo),
        ));
    }
    if policy
        .repositories
        .get(&repo)
        .is_some_and(|rule| rule.policy == RepositoryPolicy::Observe)
    {
        return Err(SkipClose::new(
            "observe_repository",
            workspace_id,
            Some(repo),
        ));
    }
    Ok(VerifiedWorktree {
        path,
        forge,
        repo,
        branch: tree.branch.clone(),
    })
}

fn parse_origin_repository(origin: &str) -> Option<(Forge, RepositoryId)> {
    if let Some(raw) = github_repository(origin)
        && let Ok(repo) = RepositoryId::parse(raw)
    {
        return Some((Forge::Github, repo));
    }
    if let Some(raw) = bitbucket_repository(origin)
        && let Ok(repo) = RepositoryId::parse(raw)
    {
        return Some((Forge::Bitbucket, repo));
    }
    None
}
