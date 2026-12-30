mod model;

pub use model::{
    GithubLifecyclePilotHistory, GithubLifecyclePilotReport, GithubLifecycleRuntime,
    PilotItemOutcome,
};
pub(crate) use model::{
    legacy_cleanup_excluded_by_pilot, legacy_decision_excluded_by_pilot,
    legacy_ticket_excluded_by_lifecycle,
};

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, CoordinatorId, DegradedScopes, RepositoryId, Timestamp,
    lifecycle::{
        BatchBudget, BatchWorkItem, WorkItemCommand, WorkItemId, WorkItemOutcome, reconcile_batch,
    },
};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::{
    lifecycle::{DEFAULT_INTENTION_LEASE_TTL_SECS, LifecycleRetentionPolicy},
    store::{MachineState, RunLock, RunMode},
};

use crate::{
    plan::PlanPolicy,
    run::{RunError, dispatch::SystemDispatchCommand},
};

use super::{
    execute::{
        BatchItemInput, ExecutedItemOutcome, LifecyclePassConfig, execute_github_lifecycle_batch,
    },
    live_ports::{MultiRepoLiveGithubPort, project_pass_item},
    observe::{
        GithubAdapterScope, GithubObservationContext, absorb_observations,
        collect_github_work_items_by_repo, github_ticket_work_key,
    },
    ports::LifecycleExecutionPort,
};

#[expect(
    clippy::too_many_arguments,
    reason = "executes unified GitHub lifecycle exclusively for pilot repositories under RunLock"
)]
pub(crate) fn execute_github_pilot_pass(
    lock: &RunLock,
    state: &mut MachineState,
    github_adapter: Option<&AdapterResult>,
    github_scope: Option<&GithubAdapterScope>,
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
    let work_items_by_repo = collect_github_work_items_by_repo(
        state.lifecycles(),
        github_adapter,
        &pilot_repo_set,
        policy.only_work.as_deref(),
    );

    let retention = LifecycleRetentionPolicy::default();
    let default_runtime = GithubLifecycleRuntime::default();
    let rt = runtime.unwrap_or(&default_runtime);
    let dry_run = lock.mode() != RunMode::Live || !rt.allow_external_effects;
    let owner = match rt.owner.clone() {
        Some(owner) => owner,
        None => CoordinatorId::parse("supervisor-live").map_err(RunError::Validation)?,
    };
    let ctx = GithubObservationContext {
        github_adapter,
        degraded: degraded.get(&AdapterId::Github),
        include_issues: github_scope.is_none_or(|scope| scope.include_issues),
        scoped_repositories: github_scope.map(|scope| &scope.repositories),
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
        repo_checkouts: &rt.repo_checkouts,
        policy,
        commands: SystemDispatchCommand {
            timeout: rt.command_timeout.max(Duration::from_secs(12)),
        },
    };
    let port: &dyn LifecycleExecutionPort = rt.execution_port.unwrap_or(&fallback_port);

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
            &ctx,
            rt,
            &owner,
            port,
            dry_run,
            global_remaining,
            &mut remaining_starts,
            retention,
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
    ctx: &GithubObservationContext<'_>,
    rt: &GithubLifecycleRuntime<'_>,
    owner: &CoordinatorId,
    port: &dyn LifecycleExecutionPort,
    dry_run: bool,
    global_remaining: usize,
    remaining_starts: &mut usize,
    retention: LifecycleRetentionPolicy,
    report: &mut GithubLifecyclePilotReport,
) -> Result<usize, RunError> {
    let repo_cap = ctx
        .policy
        .repositories
        .get(repo)
        .and_then(|rule| rule.active_cap)
        .unwrap_or(ctx.policy.caps.active_per_repo)
        .min(1);
    let active_limit = global_remaining.min(repo_cap);
    let batch_inputs = build_pilot_batch_inputs(state, ctx, rt, ids);
    if dry_run {
        evaluate_pilot_dry_run(
            state,
            repo,
            &batch_inputs,
            active_limit,
            remaining_starts,
            rt.completion_confirm_secs,
            ctx.now,
            report,
        );
        return Ok(0);
    }
    let config = LifecyclePassConfig {
        owner: owner.clone(),
        active_limit,
        new_starts_per_pass: *remaining_starts,
        completion_confirm_secs: rt.completion_confirm_secs,
        lease_ttl_secs: DEFAULT_INTENTION_LEASE_TTL_SECS,
        retention,
    };
    let batch_report =
        execute_github_lifecycle_batch(lock, state, &batch_inputs, port, &config, ctx.now)?;
    Ok(record_live_batch_outcomes(
        state,
        repo,
        batch_report.outcomes,
        remaining_starts,
        report,
    ))
}

fn build_pilot_batch_inputs(
    state: &MachineState,
    ctx: &GithubObservationContext<'_>,
    rt: &GithubLifecycleRuntime<'_>,
    ids: BTreeSet<WorkItemId>,
) -> Vec<BatchItemInput> {
    let mut batch_inputs = Vec::with_capacity(ids.len());
    for id in ids {
        let (_, expected_branch, observations) = project_pass_item(state, ctx, rt, &id, true);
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
                if state
                    .lifecycles()
                    .get(&work_item_id)
                    .is_some_and(|entry| entry.lifecycle.consumes_capacity())
                {
                    consumed_in_repo += 1;
                }
                record_pilot_reconciled(
                    report,
                    repo,
                    &work_item_id,
                    command,
                    external_effect_attempted,
                    remaining_starts,
                );
            }
            ExecutedItemOutcome::Failed {
                work_item_id,
                error,
            } => {
                record_pilot_failure(report, repo, &work_item_id, error);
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
                record_pilot_reconciled(
                    report,
                    repo,
                    &work_item_id,
                    command,
                    false,
                    remaining_starts,
                );
            }
            WorkItemOutcome::Failed {
                work_item_id,
                error,
            } => {
                record_pilot_failure(report, repo, &work_item_id, error.to_string());
            }
        }
    }
}

fn record_pilot_reconciled(
    report: &mut GithubLifecyclePilotReport,
    repo: &RepositoryId,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    external_effect_attempted: bool,
    remaining_starts: &mut usize,
) {
    if command.consumes_start_budget() {
        *remaining_starts = remaining_starts.saturating_sub(1);
    }
    report.reconciled_items += 1;
    if external_effect_attempted {
        report.external_effects_attempted += 1;
    }
    report.outcomes.push(PilotItemOutcome {
        work_key: github_ticket_work_key(work_item_id),
        work_item_id: work_item_id.to_string(),
        repository: repo.clone(),
        command: Some(command),
        external_effect_attempted,
        error: None,
    });
}

fn record_pilot_failure(
    report: &mut GithubLifecyclePilotReport,
    repo: &RepositoryId,
    work_item_id: &WorkItemId,
    error: String,
) {
    report.failed_items += 1;
    report.outcomes.push(PilotItemOutcome {
        work_key: github_ticket_work_key(work_item_id),
        work_item_id: work_item_id.to_string(),
        repository: repo.clone(),
        command: None,
        external_effect_attempted: false,
        error: Some(error),
    });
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
