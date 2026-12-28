mod model;

pub use model::{
    GithubLifecycleShadowHistory, GithubLifecycleShadowReport, RecordedShadowDivergence,
    ShadowAction, ShadowDivergence, ShadowDivergenceSeverity, ShadowItemComparison,
};

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AgentStatus, DegradedScopes, Forge, RepositoryId, Timestamp,
    lifecycle::{
        BatchBudget, BatchWorkItem, IntentionKind, WorkItemCommand, WorkItemId, WorkItemOutcome,
        reconcile_batch,
    },
};
use agent_supervisor_planning::{CandidateKind, Reason};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::{
    lifecycle::LifecycleRetentionPolicy,
    store::{DecisionId, DecisionStatus, MachineState},
};

use crate::plan::{Plan, PlanPolicy};

use super::{
    live_ports::{expected_branch_and_head, inspect_pass_checkout},
    observe::{
        CheckoutInspector, GithubObservationContext, absorb_observations, github_ticket_work_key,
        github_work_item_id, project_github_observations,
    },
    pilot::GithubLifecycleRuntime,
};

#[expect(
    clippy::too_many_arguments,
    reason = "evaluates unified GitHub lifecycle purely alongside legacy pass outputs"
)]
pub fn evaluate_github_shadow_pass(
    state: &MachineState,
    github_adapter: Option<&AdapterResult>,
    herdr: &HerdrSnapshot,
    active_worktrees: &[ActiveWorktree],
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
    legacy_plan: &Plan,
    sent_decisions: &[DecisionId],
    policy: &PlanPolicy,
    now: &Timestamp,
    runtime: Option<&GithubLifecycleRuntime<'_>>,
) -> Option<GithubLifecycleShadowReport> {
    if !policy.has_github_shadow_repos() {
        return None;
    }
    let shadow_repos: Vec<RepositoryId> = policy
        .github_lifecycle_modes
        .iter()
        .filter(|(_, mode)| **mode == agent_supervisor_config::GithubLifecycleMode::Shadow)
        .map(|(repo, _)| repo.clone())
        .collect();
    let shadow_repo_set: BTreeSet<&RepositoryId> = shadow_repos.iter().collect();
    let work_items_by_repo = collect_shadow_work_items(state, github_adapter, &shadow_repo_set);

    let retention = LifecycleRetentionPolicy::default();
    let github_degraded = degraded.get(&AdapterId::Github);
    let completion_confirm_secs = runtime.map_or_else(
        || u64::from(crate::run::dispatch::DEFAULT_COMPLETION_CONFIRM_SECS),
        |rt| rt.completion_confirm_secs,
    );
    let empty_checkouts = BTreeMap::new();
    let repo_checkouts = runtime.map_or(&empty_checkouts, |rt| &rt.repo_checkouts);
    let explicit_inspector = runtime.and_then(|rt| rt.checkout_inspector);
    let command_timeout = runtime.map_or(Duration::from_secs(15), |rt| rt.command_timeout);
    let ctx = GithubObservationContext {
        github_adapter,
        degraded: github_degraded,
        include_issues: true,
        herdr,
        active_worktrees,
        policy,
        now,
        stale_budget_secs: retention.observation_stale_budget_secs,
    };

    let mut report = GithubLifecycleShadowReport {
        repositories: shadow_repos,
        ..GithubLifecycleShadowReport::default()
    };
    let mut remaining_starts = policy.caps.new_starts_per_pass;

    for (repo, ids) in work_items_by_repo {
        evaluate_shadow_repo(
            &repo,
            ids,
            state,
            github_adapter,
            &ctx,
            explicit_inspector,
            repo_checkouts,
            command_timeout,
            legacy_plan,
            sent_decisions,
            policy,
            completion_confirm_secs,
            &mut remaining_starts,
            &mut report,
        );
    }

    Some(report)
}

fn collect_shadow_work_items(
    state: &MachineState,
    github_adapter: Option<&AdapterResult>,
    shadow_repo_set: &BTreeSet<&RepositoryId>,
) -> BTreeMap<RepositoryId, BTreeSet<WorkItemId>> {
    let mut work_items_by_repo: BTreeMap<RepositoryId, BTreeSet<WorkItemId>> = BTreeMap::new();
    for entry in state.lifecycles().items().values() {
        let id = entry.lifecycle.id();
        if id.repository().forge() == Forge::Github
            && shadow_repo_set.contains(id.repository().id())
        {
            work_items_by_repo
                .entry(id.repository().id().clone())
                .or_default()
                .insert(id.clone());
        }
    }
    if let Some(adapter) = github_adapter {
        for ticket in adapter.tickets() {
            if let Some(id) = github_work_item_id(ticket, state.lifecycles())
                && shadow_repo_set.contains(id.repository().id())
            {
                work_items_by_repo
                    .entry(id.repository().id().clone())
                    .or_default()
                    .insert(id);
            }
        }
    }
    work_items_by_repo
}

#[expect(
    clippy::too_many_arguments,
    reason = "evaluates one shadow repository purely against the legacy plan and records divergences"
)]
fn evaluate_shadow_repo(
    repo: &RepositoryId,
    ids: BTreeSet<WorkItemId>,
    state: &MachineState,
    github_adapter: Option<&AdapterResult>,
    ctx: &GithubObservationContext<'_>,
    explicit_inspector: Option<&dyn CheckoutInspector>,
    repo_checkouts: &BTreeMap<RepositoryId, PathBuf>,
    command_timeout: Duration,
    legacy_plan: &Plan,
    sent_decisions: &[DecisionId],
    policy: &PlanPolicy,
    completion_confirm_secs: u64,
    remaining_starts: &mut usize,
    report: &mut GithubLifecycleShadowReport,
) {
    let repo_cap = policy
        .repositories
        .get(repo)
        .and_then(|rule| rule.active_cap)
        .unwrap_or(policy.caps.active_per_repo);
    let mut cloned_entries = Vec::with_capacity(ids.len());
    let mut projected_observations = Vec::with_capacity(ids.len());

    for id in ids {
        let mut entry = state.lifecycles().get(&id).cloned().unwrap_or_else(|| {
            agent_supervisor_store::lifecycle::LifecycleEntry::new(id.clone(), ctx.now.clone())
        });
        let (expected_branch, expected_head) = expected_branch_and_head(&entry, github_adapter);
        let checkout = inspect_pass_checkout(
            explicit_inspector,
            repo_checkouts,
            command_timeout,
            ctx.herdr,
            ctx.active_worktrees,
            &id,
            &expected_branch,
            expected_head.as_ref(),
            false,
        );
        let observations = project_github_observations(&entry, ctx, checkout);
        absorb_observations(&mut entry, &observations, ctx.now);
        cloned_entries.push(entry);
        projected_observations.push(observations);
    }

    let repo_active_used = cloned_entries
        .iter()
        .filter(|entry| entry.lifecycle.consumes_capacity())
        .count();
    let other_active = legacy_plan
        .capacity
        .active
        .used
        .saturating_sub(repo_active_used);
    let remaining_global = policy.caps.active_agents.saturating_sub(other_active);
    let batch_items: Vec<BatchWorkItem<'_>> = cloned_entries
        .iter()
        .zip(projected_observations.iter())
        .map(|(entry, observations)| BatchWorkItem {
            lifecycle: &entry.lifecycle,
            observations: Ok(observations),
        })
        .collect();
    let budget = BatchBudget {
        active_limit: remaining_global.min(repo_cap),
        new_starts_per_pass: *remaining_starts,
        now: ctx.now.clone(),
        completion_confirm_secs,
    };

    for outcome in reconcile_batch(&batch_items, &budget) {
        let WorkItemOutcome::Reconciled {
            work_item_id,
            command,
        } = outcome
        else {
            continue;
        };
        if command.consumes_start_budget() {
            *remaining_starts = remaining_starts.saturating_sub(1);
        }
        record_shadow_comparison(
            repo,
            &work_item_id,
            command,
            legacy_plan,
            sent_decisions,
            state,
            ctx.herdr,
            ctx.degraded,
            report,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "compares one reconciled command against legacy pass outputs and records divergences"
)]
fn record_shadow_comparison(
    repo: &RepositoryId,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    legacy_plan: &Plan,
    sent_decisions: &[DecisionId],
    state: &MachineState,
    herdr: &HerdrSnapshot,
    github_degraded: Option<&DegradedScopes>,
    report: &mut GithubLifecycleShadowReport,
) {
    let work_key = github_ticket_work_key(work_item_id);
    let unified_action = classify_unified_command(&command);
    let (legacy_action, legacy_detail) = classify_legacy_decision(
        &work_key,
        repo,
        legacy_plan,
        sent_decisions,
        state,
        herdr,
        github_degraded,
    );
    let diverged = legacy_action != unified_action;
    report.evaluated_items += 1;
    if diverged {
        let severity =
            if legacy_action.has_external_effect() || unified_action.has_external_effect() {
                report.critical_divergence_count += 1;
                ShadowDivergenceSeverity::Critical
            } else {
                ShadowDivergenceSeverity::Advisory
            };
        report.divergence_count += 1;
        report.divergences.push(ShadowDivergence {
            work_item_id: work_item_id.to_string(),
            work_key: work_key.clone(),
            repository: repo.clone(),
            severity,
            legacy_action,
            legacy_detail: legacy_detail.clone(),
            unified_action,
            unified_command: command.clone(),
        });
    } else {
        report.matching_items += 1;
    }
    report.items.push(ShadowItemComparison {
        work_item_id: work_item_id.to_string(),
        work_key,
        repository: repo.clone(),
        legacy_action,
        legacy_detail,
        unified_action,
        unified_command: command,
        diverged,
    });
}

const fn classify_unified_command(command: &WorkItemCommand) -> ShadowAction {
    match command {
        WorkItemCommand::StartSession
        | WorkItemCommand::ResumeSession
        | WorkItemCommand::DispatchPendingIntention {
            kind: IntentionKind::StartSession | IntentionKind::ResumeSession,
            ..
        } => ShadowAction::Launch,
        WorkItemCommand::CleanupWorkspace { .. }
        | WorkItemCommand::DispatchPendingIntention {
            kind: IntentionKind::CleanupWorkspace,
            ..
        } => ShadowAction::Cleanup,
        WorkItemCommand::EscalateToHuman { .. } | WorkItemCommand::AwaitHuman { .. } => {
            ShadowAction::Escalate
        }
        WorkItemCommand::Suspend { .. } => ShadowAction::Suspend,
        WorkItemCommand::NoOp { .. }
        | WorkItemCommand::ResolveObsoleteEscalation { .. }
        | WorkItemCommand::ProbeUncertainIntention { .. }
        | WorkItemCommand::ConfirmSessionCompletion { .. } => ShadowAction::NoOp,
    }
}

fn classify_legacy_decision(
    work_key: &str,
    repo: &RepositoryId,
    legacy_plan: &Plan,
    sent_decisions: &[DecisionId],
    state: &MachineState,
    herdr: &HerdrSnapshot,
    github_degraded: Option<&DegradedScopes>,
) -> (ShadowAction, String) {
    if sent_decisions.iter().any(|id| {
        state
            .find_decision(id)
            .and_then(|d| crate::run::planning_work_id_for_decision(d, state, herdr))
            .as_deref()
            == Some(work_key)
    }) {
        return (ShadowAction::Launch, "dispatch:sent".to_owned());
    }

    let matching_items: Vec<_> = legacy_plan
        .items
        .iter()
        .filter(|item| item.candidate.work_id == work_key)
        .collect();

    if let Some(selected) = matching_items
        .iter()
        .find(|item| item.reason == Reason::Selected)
    {
        return if selected.candidate.kind == CandidateKind::Cleanup {
            (ShadowAction::Cleanup, "plan:selected_cleanup".to_owned())
        } else {
            (ShadowAction::Launch, "plan:selected".to_owned())
        };
    }

    if herdr.agents().iter().any(|agent| {
        agent.status() == AgentStatus::Unknown
            && agent
                .issue_key()
                .is_some_and(|key| key.as_str() == work_key)
    }) {
        return (
            ShadowAction::Suspend,
            "herdr:agent_status_unknown".to_owned(),
        );
    }

    if herdr.agents().iter().any(|agent| {
        agent.status() == AgentStatus::Blocked
            && agent
                .issue_key()
                .is_some_and(|key| key.as_str() == work_key)
    }) {
        return (ShadowAction::Escalate, "herdr:agent_blocked".to_owned());
    }

    if let Some(item) = matching_items
        .iter()
        .find(|item| item.candidate.is_ticket_start())
        .or_else(|| matching_items.first())
    {
        let action = classify_legacy_reason(item.reason);
        return (action, format!("plan:{}", item.reason.as_str()));
    }

    if state.decisions().iter().any(|decision| {
        decision.status() == DecisionStatus::AwaitingHuman
            && crate::run::planning_work_id_for_decision(decision, state, herdr).as_deref()
                == Some(work_key)
    }) {
        return (ShadowAction::Escalate, "state:awaiting_human".to_owned());
    }

    if herdr.has_unresolved_workspaces()
        || !herdr.partial_errors().is_empty()
        || github_degraded.is_some_and(|scopes| scopes.covers_repository(Forge::Github, repo))
    {
        return (ShadowAction::Suspend, "source:degraded".to_owned());
    }

    (ShadowAction::NoOp, "plan:absent".to_owned())
}

const fn classify_legacy_reason(reason: Reason) -> ShadowAction {
    match reason {
        Reason::Selected => ShadowAction::Launch,
        Reason::Degraded => ShadowAction::Suspend,
        Reason::Blocked | Reason::WorkflowHuman | Reason::ReviewVerdictHuman => {
            ShadowAction::Escalate
        }
        Reason::WaitingForCi
        | Reason::ReviewNotRequested
        | Reason::Observe
        | Reason::NotAssigned
        | Reason::AssignedElsewhere
        | Reason::NoAgent
        | Reason::NeedsDesign
        | Reason::NeedsTriage
        | Reason::Closed
        | Reason::LinkedPr
        | Reason::ActiveSession
        | Reason::WaitDependency
        | Reason::DependencyConfirmation
        | Reason::RunningDependencyConflict
        | Reason::Paused
        | Reason::Handled
        | Reason::Ignored
        | Reason::Reserved
        | Reason::Cooldown
        | Reason::Retry
        | Reason::UnresolvedWorkflowStep
        | Reason::WorkflowWait
        | Reason::QuotaUnknown
        | Reason::QuotaExceeded
        | Reason::OutsideWindow
        | Reason::Debounce
        | Reason::HourlyCap
        | Reason::ManualOverflow
        | Reason::ActiveCapacity
        | Reason::OpenTaskCapacity
        | Reason::RepositoryCapacity
        | Reason::ProviderCapacity
        | Reason::ProviderOutage
        | Reason::PassCapacity => ShadowAction::NoOp,
    }
}
