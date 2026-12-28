use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use agent_supervisor_config::Action;
use agent_supervisor_domain::{
    AdapterResult, CommitSha, RepositoryId,
    lifecycle::{ObservedCheckout, PullRequestLifecycle, UnknownReason, WorkItemId},
};
use agent_supervisor_forge::dispatch::GithubDispatchAdapter;
use agent_supervisor_process::{
    git::{JsonGitAdapter, SystemGitAdapter},
    herdr::{ActiveWorktree, HerdrCliAdapter, HerdrSnapshot},
};
use agent_supervisor_store::lifecycle::LifecycleEntry;

use crate::{
    plan::PlanPolicy,
    run::dispatch::{CommandRunnerBridge, SystemDispatchCommand},
};

use super::{
    observe::{
        CheckoutInspection, CheckoutInspector, default_github_branch, github_ticket_work_key,
        inspect_git_checkout,
    },
    ports::{
        CleanupEffectOutcome, CleanupEffectRequest, ExternalProbeResult, LaunchEffectOutcome,
        LaunchEffectRequest, LifecycleExecutionPort, LiveGithubLifecyclePort, ProbeRequest,
        parse_non_empty,
    },
};

pub(super) struct MultiRepoLiveGithubPort<'a> {
    pub repo_checkouts: &'a BTreeMap<RepositoryId, PathBuf>,
    pub policy: &'a PlanPolicy,
    pub commands: SystemDispatchCommand,
}

impl MultiRepoLiveGithubPort<'_> {
    fn resolve_launch_settings(&self, work_item_id: &WorkItemId) -> (String, String) {
        let repo = work_item_id.repository().id();
        let default_prompt = format!(
            "Work on GitHub issue {} and open a pull request.",
            github_ticket_work_key(work_item_id)
        );
        let Some(resolution) = self.policy.workflow_resolutions.get(repo) else {
            return ("codex".to_owned(), default_prompt);
        };
        for (workflow_name, workflow) in &resolution.resolved.workflows {
            for (step_name, step) in &workflow.steps {
                let is_issue_start = step.action == Some(Action::Agent)
                    && step
                        .on
                        .iter()
                        .flatten()
                        .any(|trigger| trigger == "issue_ready");
                if !is_issue_start {
                    continue;
                }
                let harness = resolution
                    .profiles(workflow_name, step_name)
                    .first()
                    .map_or_else(
                        || "codex".to_owned(),
                        |profile| profile.definition.harness.as_str().to_owned(),
                    );
                return (harness, default_prompt);
            }
        }
        ("codex".to_owned(), default_prompt)
    }
}

impl LifecycleExecutionPort for MultiRepoLiveGithubPort<'_> {
    fn probe_external(&self, request: &ProbeRequest) -> ExternalProbeResult {
        let Some(repo_root) = self
            .repo_checkouts
            .get(request.work_item_id.repository().id())
        else {
            return ExternalProbeResult {
                outcome: agent_supervisor_domain::lifecycle::ProbeOutcome::StillUnknown {
                    reason: UnknownReason::SourceUnavailable {
                        detail: parse_non_empty(
                            "missing configured checkout for pilot repository",
                            "missing checkout",
                        ),
                    },
                },
                observed_session: None,
                observed_pr: None,
            };
        };
        let bridge = CommandRunnerBridge(&self.commands);
        let herdr = HerdrCliAdapter { commands: &bridge };
        let git = JsonGitAdapter { commands: &bridge };
        let github = GithubDispatchAdapter { commands: &bridge };
        let port = LiveGithubLifecyclePort {
            herdr: &herdr,
            git: &git,
            github: &github,
            repo_root,
            agent_kind: "codex",
            prompt: "",
        };
        port.probe_external(request)
    }

    fn execute_launch(&self, request: &LaunchEffectRequest) -> LaunchEffectOutcome {
        let Some(repo_root) = self
            .repo_checkouts
            .get(request.work_item_id.repository().id())
        else {
            return LaunchEffectOutcome::FailedBeforeEffect {
                reason: parse_non_empty(
                    "missing configured checkout for pilot repository",
                    "missing checkout",
                ),
            };
        };
        let (agent_kind, prompt) = self.resolve_launch_settings(&request.work_item_id);
        let bridge = CommandRunnerBridge(&self.commands);
        let herdr = HerdrCliAdapter { commands: &bridge };
        let git = JsonGitAdapter { commands: &bridge };
        let github = GithubDispatchAdapter { commands: &bridge };
        let port = LiveGithubLifecyclePort {
            herdr: &herdr,
            git: &git,
            github: &github,
            repo_root,
            agent_kind: &agent_kind,
            prompt: &prompt,
        };
        port.execute_launch(request)
    }

    fn execute_cleanup(&self, request: &CleanupEffectRequest) -> CleanupEffectOutcome {
        let Some(repo_root) = self
            .repo_checkouts
            .get(request.work_item_id.repository().id())
        else {
            return CleanupEffectOutcome::Uncertain {
                reason: parse_non_empty(
                    "missing configured checkout for pilot repository",
                    "missing checkout",
                ),
            };
        };
        let bridge = CommandRunnerBridge(&self.commands);
        let herdr = HerdrCliAdapter { commands: &bridge };
        let git = JsonGitAdapter { commands: &bridge };
        let github = GithubDispatchAdapter { commands: &bridge };
        let port = LiveGithubLifecyclePort {
            herdr: &herdr,
            git: &git,
            github: &github,
            repo_root,
            agent_kind: "codex",
            prompt: "",
        };
        port.execute_cleanup(request)
    }
}

pub(super) fn expected_branch_and_head(
    entry: &LifecycleEntry,
    github_adapter: Option<&AdapterResult>,
) -> (String, Option<CommitSha>) {
    let id = entry.lifecycle.id();
    let expected_branch = entry
        .lifecycle
        .pull_request()
        .published()
        .and_then(|pr| pr.source_branch().map(|b| b.as_str().to_owned()))
        .unwrap_or_else(|| default_github_branch(id));
    let expected_head = match entry.lifecycle.pull_request() {
        PullRequestLifecycle::Open { pr, .. }
        | PullRequestLifecycle::MergedInEpoch { pr, .. }
        | PullRequestLifecycle::ClosedInEpoch { pr, .. } => Some(pr.head_sha().clone()),
        PullRequestLifecycle::None => find_fresh_pr_head(id, github_adapter),
    };
    (expected_branch, expected_head)
}

fn find_fresh_pr_head(
    id: &WorkItemId,
    github_adapter: Option<&AdapterResult>,
) -> Option<CommitSha> {
    let adapter = github_adapter?;
    let work_key = github_ticket_work_key(id);
    let ticket = adapter
        .tickets()
        .iter()
        .find(|t| t.key().as_str() == work_key)?;
    for linked in &ticket.scheduling().linked_pull_requests {
        if let Some(pr) = adapter
            .pull_requests()
            .iter()
            .find(|pr| pr.key().to_string() == *linked)
        {
            return Some(pr.head_sha().clone());
        }
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "resolves checkout inspection across injected inspectors, repo checkouts, and fallback"
)]
pub(super) fn inspect_pass_checkout(
    explicit_inspector: Option<&dyn CheckoutInspector>,
    repo_checkouts: &BTreeMap<RepositoryId, PathBuf>,
    command_timeout: Duration,
    herdr: &HerdrSnapshot,
    active_worktrees: &[ActiveWorktree],
    id: &WorkItemId,
    expected_branch: &str,
    expected_head: Option<&CommitSha>,
    require_configured_checkout: bool,
) -> CheckoutInspection {
    if let Some(inspector) = explicit_inspector {
        return inspector.inspect(id, expected_branch, expected_head);
    }
    if let Some(repo_root) = repo_checkouts.get(id.repository().id()) {
        let git = SystemGitAdapter {
            timeout: command_timeout,
        };
        return inspect_git_checkout(
            &git,
            repo_root,
            active_worktrees,
            id,
            expected_branch,
            expected_head,
        );
    }
    if require_configured_checkout {
        return CheckoutInspection::Unavailable {
            detail: format!(
                "missing configured checkout for pilot repository {}",
                id.repository().id()
            ),
        };
    }
    if herdr.has_unresolved_workspaces() || !herdr.partial_errors().is_empty() {
        return CheckoutInspection::Partial {
            scope: "checkout:herdr_degraded".to_owned(),
        };
    }
    let work_key = github_ticket_work_key(id);
    let has_worktree = active_worktrees.iter().any(|wt| {
        wt.issue_key
            .as_ref()
            .is_some_and(|key| key.as_str() == work_key)
    });
    if has_worktree {
        CheckoutInspection::Partial {
            scope: "checkout:uninspected_worktree".to_owned(),
        }
    } else {
        CheckoutInspection::Complete(ObservedCheckout::Absent)
    }
}
