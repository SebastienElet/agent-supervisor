use std::collections::BTreeSet;

use agent_supervisor_domain::{PullRequestNumber, RepositoryId};
use agent_supervisor_forge::cleanup::CleanupPullRequestSummary;
use agent_supervisor_process::git::github_repository;
use agent_supervisor_store::{cleanup::CleanupRecord, store::MachineState};

use super::{CleanupConfig, CleanupPorts, is_workspace_unknown};

pub(super) fn discover_untracked_worktrees(
    state: &mut MachineState,
    config: &CleanupConfig,
    ports: &CleanupPorts<'_>,
) {
    let Ok(workspaces) = ports.herdr.list_workspaces() else {
        return;
    };
    let mut checked_branches = BTreeSet::new();
    for workspace in workspaces {
        if is_workspace_unknown(ports, &workspace) {
            continue;
        }
        let Some(worktree) = workspace.worktree else {
            continue;
        };
        if !worktree.is_linked_worktree || !worktree.checkout_path.is_absolute() {
            continue;
        }
        let Ok(path) = worktree.checkout_path.canonicalize() else {
            continue;
        };
        let Ok(remote) = ports.git.origin_url(&path) else {
            continue;
        };
        let Some(repo_name) = github_repository(&remote) else {
            continue;
        };
        let Some(configured_repo) = config
            .repositories
            .iter()
            .find(|repo| repo.eq_ignore_ascii_case(repo_name))
        else {
            continue;
        };
        let Ok(repository) = RepositoryId::parse(configured_repo) else {
            continue;
        };
        let Ok(trees) = ports.git.worktrees(&path) else {
            continue;
        };
        let Some(tree) = trees
            .iter()
            .find(|tree| tree.path.canonicalize().ok().as_ref() == Some(&path))
        else {
            continue;
        };
        let Some(root) = trees
            .first()
            .and_then(|first| first.path.canonicalize().ok())
        else {
            continue;
        };
        if root == path {
            continue;
        }
        let Some(branch) = tree.branch.as_deref() else {
            continue;
        };
        if branch == "main" || branch.starts_with('-') {
            continue;
        }
        let local_tip = ports.git.branch_tip(&root, branch).ok().flatten();
        if is_targeted_incomplete_cleanup(
            state,
            &repository,
            workspace.id.as_str(),
            branch,
            local_tip.as_deref(),
        ) {
            continue;
        }
        if !checked_branches.insert((repository.as_str().to_ascii_lowercase(), branch.to_owned())) {
            continue;
        }
        let Ok(pull_requests) = ports
            .forge
            .list_pull_requests_for_branch(&repository, branch)
        else {
            continue;
        };
        let Some(number) = select_merged_pull_request(&pull_requests, branch, local_tip.as_deref())
        else {
            continue;
        };
        let already_tracked = state.cleanups().iter().any(|record| {
            record
                .repository
                .as_str()
                .eq_ignore_ascii_case(repository.as_str())
                && record.number == number
        });
        if !already_tracked {
            state.cleanups_mut().push(CleanupRecord {
                repository,
                number,
                target: None,
                complete: false,
                events: Vec::new(),
            });
        }
    }
}

fn is_targeted_incomplete_cleanup(
    state: &MachineState,
    repository: &RepositoryId,
    workspace_id: &str,
    branch: &str,
    local_tip: Option<&str>,
) -> bool {
    state.cleanups().iter().any(|record| {
        !record.complete
            && record
                .repository
                .as_str()
                .eq_ignore_ascii_case(repository.as_str())
            && record.target.as_ref().is_some_and(|target| {
                target.workspace == workspace_id
                    && target.branch == branch
                    && local_tip == Some(target.head.as_str())
            })
    })
}

fn select_merged_pull_request(
    pull_requests: &[CleanupPullRequestSummary],
    branch: &str,
    local_tip: Option<&str>,
) -> Option<PullRequestNumber> {
    let same_repo_branch = |summary: &&CleanupPullRequestSummary| {
        !summary.pull_request.is_cross_repository && summary.pull_request.head_ref_name == branch
    };
    if pull_requests
        .iter()
        .filter(same_repo_branch)
        .any(|summary| summary.pull_request.state == "OPEN")
    {
        return None;
    }
    let eligible: Vec<_> = pull_requests
        .iter()
        .filter(same_repo_branch)
        .filter(|summary| {
            summary.pull_request.state == "MERGED"
                && summary.pull_request.base_ref_name == "main"
                && summary.pull_request.merge_commit.is_some()
        })
        .collect();
    if let Some(tip) = local_tip
        && let Some(exact) = eligible
            .iter()
            .filter(|summary| summary.pull_request.head_ref_oid.as_str() == tip)
            .max_by_key(|summary| summary.number)
    {
        return Some(exact.number);
    }
    eligible
        .into_iter()
        .max_by_key(|summary| summary.number)
        .map(|summary| summary.number)
}
