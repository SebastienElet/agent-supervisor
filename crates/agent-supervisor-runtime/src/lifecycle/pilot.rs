mod model;

pub use model::{
    GithubLifecyclePilotHistory, GithubLifecyclePilotReport, GithubLifecycleRuntime,
    PilotItemOutcome, legacy_cleanup_excluded_by_pilot, legacy_decision_excluded_by_pilot,
    legacy_ticket_excluded_by_lifecycle,
};

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, CoordinatorId, DegradedScopes, Forge, RepositoryId, Timestamp,
    lifecycle::{BatchBudget, BatchWorkItem, WorkItemId, WorkItemOutcome, reconcile_batch},
};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::{
    lifecycle::{DEFAULT_INTENTION_LEASE_TTL_SECS, LifecycleRetentionPolicy},
    store::{MachineState, RunLock, RunMode},
};

use crate::{
    plan::PlanPolicy,
    run::{
        RunError,
        dispatch::{DEFAULT_COMPLETION_CONFIRM_SECS, SystemDispatchCommand},
    },
};

use super::{
    execute::{
        BatchItemInput, ExecutedItemOutcome, LifecyclePassConfig, execute_github_lifecycle_batch,
    },
    live_ports::{MultiRepoLiveGithubPort, expected_branch_and_head, inspect_pass_checkout},
    observe::{
        CheckoutInspector, GithubObservationContext, absorb_observations, github_ticket_work_key,
        github_work_item_id, project_github_observations,
    },
    ports::LifecycleExecutionPort,
};

#[expect(
    clippy::too_many_arguments,
    reason = "executes unified GitHub lifecycle exclusively for pilot repositories under RunLock"
)]
pub fn execute_github_pilot_pass(
    lock: &RunLock,
    state: &mut MachineState,
    github_adapter: Option<&AdapterResult>,
    herdr: &HerdrSnapshot,
    active_worktrees: &[ActiveWorktree],
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    now: &Timestamp,
    runtime: Option<&GithubLifecycleRuntime<'_>>,
) -> Result<Option<GithubLifecyclePilotReport>, RunError> {
    if !policy.has_github_pilot_repos() {
        return Ok(None);
    }
    let pilot_repos: Vec<RepositoryId> = policy
        .github_lifecycle_modes
        .iter()
        .filter(|(_, mode)| **mode == GithubLifecycleMode::Pilot)
        .map(|(repo, _)| repo.clone())
        .collect();
    let pilot_repo_set: BTreeSet<&RepositoryId> = pilot_repos.iter().collect();
    let work_items_by_repo =
        collect_pilot_work_items(state, github_adapter, &pilot_repo_set, policy);

    let retention = LifecycleRetentionPolicy::default();
    let completion_confirm_secs = runtime.map_or_else(
        || u64::from(DEFAULT_COMPLETION_CONFIRM_SECS),
        |rt| rt.completion_confirm_secs,
    );
    let empty_checkouts = BTreeMap::new();
    let repo_checkouts = runtime.map_or(&empty_checkouts, |rt| &rt.repo_checkouts);
    let explicit_inspector = runtime.and_then(|rt| rt.checkout_inspector);
    let command_timeout = runtime.map_or(Duration::from_secs(15), |rt| rt.command_timeout);
    let dry_run =
        lock.mode() != RunMode::Live || runtime.is_some_and(|rt| !rt.allow_external_effects);
    let owner = match runtime.and_then(|rt| rt.owner.clone()) {
        Some(owner) => owner,
        None => CoordinatorId::parse("supervisor-live").map_err(RunError::Validation)?,
    };
    let ctx = GithubObservationContext {
        github_adapter,
        degraded: degraded.get(&AdapterId::Github),
        include_issues: true,
        herdr,
        active_worktrees,
        policy,
        now,
        stale_budget_secs: retention.observation_stale_budget_secs,
    };

    let non_pilot_active = count_non_pilot_active_slots(state, herdr, &pilot_repo_set);
    let mut global_remaining = policy.caps.active_agents.saturating_sub(non_pilot_active);
    let mut remaining_starts = policy.caps.new_starts_per_pass.min(1);
    let fallback_port = MultiRepoLiveGithubPort {
        repo_checkouts,
        policy,
        commands: SystemDispatchCommand {
            timeout: command_timeout.max(Duration::from_secs(12)),
        },
    };
    let port: &dyn LifecycleExecutionPort = runtime
        .and_then(|rt| rt.execution_port)
        .unwrap_or(&fallback_port);

    let mut report = GithubLifecyclePilotReport {
        repositories: pilot_repos,
        dry_run,
        ..GithubLifecyclePilotReport::default()
    };

    for (repo, ids) in work_items_by_repo {
        let consumed = execute_pilot_repo(
            lock,
            state,
            &repo,
            ids,
            github_adapter,
            &ctx,
            explicit_inspector,
            repo_checkouts,
            command_timeout,
            herdr,
            active_worktrees,
            policy,
            &owner,
            port,
            dry_run,
            global_remaining,
            &mut remaining_starts,
            completion_confirm_secs,
            retention,
            now,
            &mut report,
        )?;
        global_remaining = global_remaining.saturating_sub(consumed);
    }

    Ok(Some(report))
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs one pilot repository batch under the pass lock and updates pilot report counters"
)]
fn execute_pilot_repo(
    lock: &RunLock,
    state: &mut MachineState,
    repo: &RepositoryId,
    ids: BTreeSet<WorkItemId>,
    github_adapter: Option<&AdapterResult>,
    ctx: &GithubObservationContext<'_>,
    explicit_inspector: Option<&dyn CheckoutInspector>,
    repo_checkouts: &BTreeMap<RepositoryId, PathBuf>,
    command_timeout: Duration,
    herdr: &HerdrSnapshot,
    active_worktrees: &[ActiveWorktree],
    policy: &PlanPolicy,
    owner: &CoordinatorId,
    port: &dyn LifecycleExecutionPort,
    dry_run: bool,
    global_remaining: usize,
    remaining_starts: &mut usize,
    completion_confirm_secs: u64,
    retention: LifecycleRetentionPolicy,
    now: &Timestamp,
    report: &mut GithubLifecyclePilotReport,
) -> Result<usize, RunError> {
    let repo_cap = policy
        .repositories
        .get(repo)
        .and_then(|rule| rule.active_cap)
        .unwrap_or(policy.caps.active_per_repo)
        .min(1);
    let active_limit = global_remaining.min(repo_cap);
    let batch_inputs = build_pilot_batch_inputs(
        state,
        github_adapter,
        ctx,
        explicit_inspector,
        repo_checkouts,
        command_timeout,
        herdr,
        active_worktrees,
        ids,
        now,
    );
    if dry_run {
        evaluate_pilot_dry_run(
            state,
            repo,
            &batch_inputs,
            active_limit,
            remaining_starts,
            completion_confirm_secs,
            now,
            report,
        );
        return Ok(0);
    }
    let config = LifecyclePassConfig {
        owner: owner.clone(),
        active_limit,
        new_starts_per_pass: *remaining_starts,
        completion_confirm_secs,
        lease_ttl_secs: DEFAULT_INTENTION_LEASE_TTL_SECS,
        retention,
    };
    let batch_report =
        execute_github_lifecycle_batch(lock, state, &batch_inputs, port, &config, now)?;
    Ok(record_live_batch_outcomes(
        state,
        repo,
        batch_report.outcomes,
        remaining_starts,
        report,
    ))
}

fn collect_pilot_work_items(
    state: &MachineState,
    github_adapter: Option<&AdapterResult>,
    pilot_repo_set: &BTreeSet<&RepositoryId>,
    policy: &PlanPolicy,
) -> BTreeMap<RepositoryId, BTreeSet<WorkItemId>> {
    let mut work_items_by_repo: BTreeMap<RepositoryId, BTreeSet<WorkItemId>> = BTreeMap::new();
    for entry in state.lifecycles().items().values() {
        let id = entry.lifecycle.id();
        if id.repository().forge() == Forge::Github && pilot_repo_set.contains(id.repository().id())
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
                && pilot_repo_set.contains(id.repository().id())
            {
                let work_key = github_ticket_work_key(&id);
                if policy
                    .only_work
                    .as_deref()
                    .is_some_and(|only| only != work_key)
                {
                    continue;
                }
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
    reason = "projects fresh tri-state observations and checkout state for each pilot work item"
)]
fn build_pilot_batch_inputs(
    state: &MachineState,
    github_adapter: Option<&AdapterResult>,
    ctx: &GithubObservationContext<'_>,
    explicit_inspector: Option<&dyn CheckoutInspector>,
    repo_checkouts: &BTreeMap<RepositoryId, PathBuf>,
    command_timeout: Duration,
    herdr: &HerdrSnapshot,
    active_worktrees: &[ActiveWorktree],
    ids: BTreeSet<WorkItemId>,
    now: &Timestamp,
) -> Vec<BatchItemInput> {
    let mut batch_inputs = Vec::with_capacity(ids.len());
    for id in ids {
        let entry = state.lifecycles().get(&id).cloned().unwrap_or_else(|| {
            agent_supervisor_store::lifecycle::LifecycleEntry::new(id.clone(), now.clone())
        });
        let (expected_branch, expected_head) = expected_branch_and_head(&entry, github_adapter);
        let checkout = inspect_pass_checkout(
            explicit_inspector,
            repo_checkouts,
            command_timeout,
            herdr,
            active_worktrees,
            &id,
            &expected_branch,
            expected_head.as_ref(),
            true,
        );
        let observations = project_github_observations(&entry, ctx, checkout);
        batch_inputs.push(BatchItemInput {
            work_item_id: id,
            observations: Ok(observations),
            expected_branch,
            decision_id: None,
        });
    }
    batch_inputs
}

fn record_live_batch_outcomes(
    state: &MachineState,
    repo: &RepositoryId,
    outcomes: Vec<ExecutedItemOutcome>,
    remaining_starts: &mut usize,
    report: &mut GithubLifecyclePilotReport,
) -> usize {
    let mut consumed_in_repo = 0usize;
    for outcome in outcomes {
        report.evaluated_items += 1;
        match outcome {
            ExecutedItemOutcome::Reconciled {
                work_item_id,
                command,
                external_effect_attempted,
                ..
            } => {
                if command.consumes_start_budget() {
                    *remaining_starts = remaining_starts.saturating_sub(1);
                }
                if state
                    .lifecycles()
                    .get(&work_item_id)
                    .is_some_and(|entry| entry.lifecycle.consumes_capacity())
                {
                    consumed_in_repo += 1;
                }
                report.reconciled_items += 1;
                if external_effect_attempted {
                    report.external_effects_attempted += 1;
                }
                report.outcomes.push(PilotItemOutcome {
                    work_key: github_ticket_work_key(&work_item_id),
                    work_item_id: work_item_id.to_string(),
                    repository: repo.clone(),
                    command: Some(command),
                    external_effect_attempted,
                    error: None,
                });
            }
            ExecutedItemOutcome::Failed {
                work_item_id,
                error,
            } => {
                report.failed_items += 1;
                report.outcomes.push(PilotItemOutcome {
                    work_key: github_ticket_work_key(&work_item_id),
                    work_item_id: work_item_id.to_string(),
                    repository: repo.clone(),
                    command: None,
                    external_effect_attempted: false,
                    error: Some(error),
                });
            }
        }
    }
    consumed_in_repo
}

#[expect(
    clippy::too_many_arguments,
    reason = "reconciles pilot batch purely in dry-run or observation-only mode without external effects"
)]
fn evaluate_pilot_dry_run(
    state: &MachineState,
    repo: &RepositoryId,
    batch_inputs: &[BatchItemInput],
    active_limit: usize,
    remaining_starts: &mut usize,
    completion_confirm_secs: u64,
    now: &Timestamp,
    report: &mut GithubLifecyclePilotReport,
) {
    let mut cloned_entries = Vec::with_capacity(batch_inputs.len());
    for item in batch_inputs {
        let mut entry = state
            .lifecycles()
            .get(&item.work_item_id)
            .cloned()
            .unwrap_or_else(|| {
                agent_supervisor_store::lifecycle::LifecycleEntry::new(
                    item.work_item_id.clone(),
                    now.clone(),
                )
            });
        if let Ok(obs) = &item.observations {
            absorb_observations(&mut entry, obs, now);
        }
        cloned_entries.push(entry);
    }
    let batch_items: Vec<BatchWorkItem<'_>> = cloned_entries
        .iter()
        .zip(batch_inputs.iter())
        .map(|(entry, item)| BatchWorkItem {
            lifecycle: &entry.lifecycle,
            observations: item.observations.as_ref().map_err(Clone::clone),
        })
        .collect();
    let budget = BatchBudget {
        active_limit,
        new_starts_per_pass: *remaining_starts,
        now: now.clone(),
        completion_confirm_secs,
    };
    for outcome in reconcile_batch(&batch_items, &budget) {
        report.evaluated_items += 1;
        match outcome {
            WorkItemOutcome::Reconciled {
                work_item_id,
                command,
            } => {
                if command.consumes_start_budget() {
                    *remaining_starts = remaining_starts.saturating_sub(1);
                }
                report.reconciled_items += 1;
                report.outcomes.push(PilotItemOutcome {
                    work_key: github_ticket_work_key(&work_item_id),
                    work_item_id: work_item_id.to_string(),
                    repository: repo.clone(),
                    command: Some(command),
                    external_effect_attempted: false,
                    error: None,
                });
            }
            WorkItemOutcome::Failed {
                work_item_id,
                error,
            } => {
                report.failed_items += 1;
                report.outcomes.push(PilotItemOutcome {
                    work_key: github_ticket_work_key(&work_item_id),
                    work_item_id: work_item_id.to_string(),
                    repository: repo.clone(),
                    command: None,
                    external_effect_attempted: false,
                    error: Some(error.to_string()),
                });
            }
        }
    }
}

fn count_non_pilot_active_slots(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    pilot_repos: &BTreeSet<&RepositoryId>,
) -> usize {
    let mut active_works = BTreeSet::new();
    for (work_id, execution) in &state.planning().executions {
        let is_pilot = crate::run::parse_work_repository(work_id)
            .is_some_and(|repo| pilot_repos.contains(&repo));
        if is_pilot {
            continue;
        }
        let live_active = herdr.agents().iter().any(|agent| {
            agent.terminal_id().as_str() == execution.terminal_id
                && (!execution.verified
                    || !execution.is_completion_confirmed()
                    || matches!(
                        agent.status(),
                        agent_supervisor_domain::AgentStatus::Working
                            | agent_supervisor_domain::AgentStatus::Unknown
                            | agent_supervisor_domain::AgentStatus::Blocked
                    ))
        });
        if live_active || (execution.submitted && !execution.verified) {
            active_works.insert(work_id.clone());
        }
    }
    active_works.len()
}
