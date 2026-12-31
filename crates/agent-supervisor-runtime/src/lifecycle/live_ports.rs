use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use agent_supervisor_config::Action;
use agent_supervisor_domain::{
    AdapterResult, CommitSha, HerdrRuntime, RepositoryId,
    lifecycle::{
        ObservedCheckout, PullRequestLifecycle, UnknownReason, WorkItemId, WorkItemObservations,
    },
};
use agent_supervisor_forge::dispatch::GithubDispatchAdapter;
use agent_supervisor_process::{
    git::{JsonGitAdapter, SystemGitAdapter},
    herdr::{HerdrCliAdapter, HerdrControlPort, HerdrCoreControlAdapter},
};
use agent_supervisor_store::{lifecycle::LifecycleEntry, store::MachineState};

use crate::{
    plan::PlanPolicy,
    run::dispatch::{CommandRunnerBridge, SystemDispatchCommand},
};

use super::{
    observe::{
        CheckoutInspection, GithubObservationContext, expected_github_branch,
        find_linked_pull_request, github_ticket_work_key, inspect_git_checkout,
        project_github_observations,
    },
    pilot::GithubLifecycleRuntime,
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

    fn with_live_port<T>(
        &self,
        runtime: HerdrRuntime,
        repo_root: &Path,
        agent_kind: &str,
        prompt: &str,
        run: impl FnOnce(&LiveGithubLifecyclePort<'_>) -> T,
    ) -> T {
        let bridge = CommandRunnerBridge(&self.commands);
        let tui_herdr = HerdrCliAdapter { commands: &bridge };
        let core_herdr = HerdrCoreControlAdapter::new(&bridge);
        let herdr: &dyn HerdrControlPort = match runtime {
            HerdrRuntime::Tui => &tui_herdr,
            HerdrRuntime::Core => &core_herdr,
        };
        let git = JsonGitAdapter { commands: &bridge };
        let github = GithubDispatchAdapter { commands: &bridge };
        let port = LiveGithubLifecyclePort {
            herdr,
            git: &git,
            github: &github,
            repo_root,
            agent_kind,
            prompt,
        };
        run(&port)
    }

    fn resolve_runtime(
        &self,
        work_item_id: &WorkItemId,
        terminal_id: Option<&agent_supervisor_domain::HerdrId>,
    ) -> HerdrRuntime {
        terminal_id.map_or_else(
            || self.policy.herdr_runtime(work_item_id.repository().id()),
            agent_supervisor_domain::HerdrId::runtime,
        )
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
        let runtime =
            self.resolve_runtime(&request.work_item_id, request.target.terminal_id.as_ref());
        self.with_live_port(runtime, repo_root, "codex", "", |port| {
            port.probe_external(request)
        })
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
        let runtime =
            self.resolve_runtime(&request.work_item_id, request.target.terminal_id.as_ref());
        self.with_live_port(runtime, repo_root, &agent_kind, &prompt, |port| {
            port.execute_launch(request)
        })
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
        let runtime = self.resolve_runtime(&request.work_item_id, Some(&request.terminal_id));
        self.with_live_port(runtime, repo_root, "codex", "", |port| {
            port.execute_cleanup(request)
        })
    }
}

pub(super) fn project_pass_item(
    state: &MachineState,
    ctx: &GithubObservationContext<'_>,
    rt: &GithubLifecycleRuntime<'_>,
    id: &WorkItemId,
    require_configured_checkout: bool,
) -> (LifecycleEntry, String, WorkItemObservations) {
    let entry = state
        .lifecycles()
        .get(id)
        .cloned()
        .unwrap_or_else(|| LifecycleEntry::new(id.clone(), ctx.now.clone()));
    let (expected_branch, expected_head) = expected_branch_and_head(&entry, ctx.github_adapter);
    let checkout = inspect_pass_checkout(
        rt,
        ctx,
        id,
        &expected_branch,
        expected_head.as_ref(),
        require_configured_checkout,
    );
    let observations = project_github_observations(&entry, ctx, checkout);
    (entry, expected_branch, observations)
}

fn expected_branch_and_head(
    entry: &LifecycleEntry,
    github_adapter: Option<&AdapterResult>,
) -> (String, Option<CommitSha>) {
    let id = entry.lifecycle.id();
    let expected_branch = expected_github_branch(entry);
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
    find_linked_pull_request(adapter, ticket).map(|pr| pr.head_sha().clone())
}

fn inspect_pass_checkout(
    rt: &GithubLifecycleRuntime<'_>,
    ctx: &GithubObservationContext<'_>,
    id: &WorkItemId,
    expected_branch: &str,
    expected_head: Option<&CommitSha>,
    require_configured_checkout: bool,
) -> CheckoutInspection {
    if let Some(inspector) = rt.checkout_inspector {
        return inspector.inspect(id, expected_branch, expected_head);
    }
    if let Some(repo_root) = rt.repo_checkouts.get(id.repository().id()) {
        let git = SystemGitAdapter {
            timeout: rt.command_timeout,
        };
        return inspect_git_checkout(
            &git,
            repo_root,
            ctx.active_worktrees,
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
    if ctx.herdr.has_unresolved_workspaces() || !ctx.herdr.partial_errors().is_empty() {
        return CheckoutInspection::Partial {
            scope: "checkout:herdr_degraded".to_owned(),
        };
    }
    let work_key = github_ticket_work_key(id);
    let has_worktree = ctx.active_worktrees.iter().any(|wt| {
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
