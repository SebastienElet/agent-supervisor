use std::path::Path;

use agent_supervisor_domain::{
    CommitSha, NonEmptyText,
    lifecycle::{ObservedCheckout, WorkItemId},
};
use agent_supervisor_process::{
    git::{GitRepositoryPort, github_repository},
    herdr::ActiveWorktree,
};

use super::github_ticket_work_key;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutInspection {
    Complete(ObservedCheckout),
    Partial { scope: String },
    Unavailable { detail: String },
}

pub trait CheckoutInspector {
    fn inspect(
        &self,
        work_item: &WorkItemId,
        expected_branch: &str,
        expected_head: Option<&CommitSha>,
    ) -> CheckoutInspection;
}

pub struct GitCheckoutInspector<'a> {
    pub git: &'a dyn GitRepositoryPort,
    pub repo_root: &'a Path,
    pub active_worktrees: &'a [ActiveWorktree],
}

impl CheckoutInspector for GitCheckoutInspector<'_> {
    fn inspect(
        &self,
        work_item: &WorkItemId,
        expected_branch: &str,
        expected_head: Option<&CommitSha>,
    ) -> CheckoutInspection {
        inspect_git_checkout(
            self.git,
            self.repo_root,
            self.active_worktrees,
            work_item,
            expected_branch,
            expected_head,
        )
    }
}

#[must_use]
pub fn inspect_git_checkout(
    git: &dyn GitRepositoryPort,
    repo_root: &Path,
    active_worktrees: &[ActiveWorktree],
    work_item: &WorkItemId,
    expected_branch: &str,
    expected_head: Option<&CommitSha>,
) -> CheckoutInspection {
    let origin = match git.origin_url(repo_root) {
        Ok(url) => url,
        Err(detail) => return CheckoutInspection::Unavailable { detail },
    };
    if github_repository(&origin) != Some(work_item.repository().id().as_str()) {
        return CheckoutInspection::Unavailable {
            detail: format!(
                "checkout root origin does not match repository {}",
                work_item.repository().id()
            ),
        };
    }
    let worktrees = match git.worktrees(repo_root) {
        Ok(list) => list,
        Err(detail) => return CheckoutInspection::Unavailable { detail },
    };
    let work_key = github_ticket_work_key(work_item);
    let matched = worktrees
        .iter()
        .find(|wt| wt.branch.as_deref() == Some(expected_branch))
        .or_else(|| {
            active_worktrees
                .iter()
                .find(|awt| {
                    awt.issue_key
                        .as_ref()
                        .is_some_and(|key| key.as_str() == work_key)
                })
                .and_then(|awt| worktrees.iter().find(|wt| wt.path == awt.checkout_path))
        });

    let Some(worktree) = matched else {
        return CheckoutInspection::Complete(ObservedCheckout::Absent);
    };
    let Ok(expected_branch_text) = NonEmptyText::parse(expected_branch) else {
        return CheckoutInspection::Unavailable {
            detail: "expected branch is empty".to_owned(),
        };
    };
    match worktree.branch.as_deref() {
        Some(actual) if actual == expected_branch => {}
        Some(actual) => {
            let actual_branch =
                NonEmptyText::parse(actual).unwrap_or_else(|_| expected_branch_text.clone());
            return CheckoutInspection::Complete(ObservedCheckout::BranchConflict {
                expected_branch: expected_branch_text,
                actual_branch,
            });
        }
        None => {
            let Ok(detached) = NonEmptyText::parse("detached-head") else {
                return CheckoutInspection::Unavailable {
                    detail: "worktree is on detached HEAD".to_owned(),
                };
            };
            return CheckoutInspection::Complete(ObservedCheckout::BranchConflict {
                expected_branch: expected_branch_text,
                actual_branch: detached,
            });
        }
    }

    let clean = match git.is_worktree_clean(&worktree.path) {
        Ok(clean) => clean,
        Err(detail) => return CheckoutInspection::Unavailable { detail },
    };
    if !clean {
        return CheckoutInspection::Complete(ObservedCheckout::DirtyUnpublishedWork {
            branch: expected_branch_text,
        });
    }
    let head = match git.head(&worktree.path) {
        Ok(head) => head,
        Err(detail) => return CheckoutInspection::Unavailable { detail },
    };
    if let Some(expected) = expected_head
        && head != *expected
    {
        return CheckoutInspection::Complete(ObservedCheckout::StaleHead {
            branch: expected_branch_text,
            expected_head: expected.clone(),
            local_head: head,
        });
    }
    CheckoutInspection::Complete(ObservedCheckout::CleanOnExpectedBranch {
        branch: expected_branch_text,
        head_sha: head,
    })
}
