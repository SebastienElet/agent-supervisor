use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{
    AdapterId, DegradedScopes, Timestamp,
    lifecycle::{PullRequestLifecycle, WorkItemId},
};
use agent_supervisor_planning::Workload;
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::{
    lifecycle::LifecycleRetentionPolicy,
    store::{MachineState, RunLockAcquisition, RunMode, StateStore},
};

use crate::{
    plan::PlanPolicy,
    run::{AdapterSource, HerdrSource, RunError},
    self_update::{SelfUpdateReport, SelfUpdateRunConfig, SelfUpdateRunner},
};

use super::{
    execute::{
        BatchExecutionReport, BatchItemInput, LifecyclePassConfig, execute_github_lifecycle_batch,
    },
    observe::{
        CheckoutInspection, CheckoutInspector, GithubObservationContext, absorb_observations,
        default_github_branch, github_ticket_work_key, github_work_item_id,
        project_github_observations,
    },
    ports::LifecycleExecutionPort,
};

#[derive(Debug)]
pub struct GithubLifecyclePassOutcome {
    pub report: BatchExecutionReport,
    pub self_update: Option<SelfUpdateReport>,
}

/// Synchronizes GitHub `WorkItemLifecycle` aggregates in `MachineState` from the current pass
/// observations and applies bounded compaction before atomic persistence.
pub fn sync_github_pass_lifecycles(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    active_worktrees: &[ActiveWorktree],
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    now: &Timestamp,
) {
    let Some(github_adapter) = state.adapter(AdapterId::Github).cloned() else {
        return;
    };
    let github_degraded = degraded.get(&AdapterId::Github);
    let retention = LifecycleRetentionPolicy::default();

    let mut work_items: BTreeSet<WorkItemId> = state
        .lifecycles()
        .items()
        .values()
        .map(|entry| entry.lifecycle.id().clone())
        .collect();
    for ticket in github_adapter.tickets() {
        if let Some(id) = github_work_item_id(ticket, state.lifecycles()) {
            work_items.insert(id);
        }
    }
    if work_items.is_empty() {
        return;
    }

    let managed_bindings: BTreeMap<String, String> = state
        .planning()
        .executions
        .iter()
        .map(|(work, execution)| (work.clone(), execution.terminal_id.clone()))
        .collect();
    let ctx = GithubObservationContext {
        github_adapter: Some(&github_adapter),
        degraded: github_degraded,
        include_issues: true,
        herdr,
        active_worktrees,
        policy,
        now,
        stale_budget_secs: retention.observation_stale_budget_secs,
    };
    for id in work_items {
        if policy.is_github_pilot(id.repository().id()) {
            continue;
        }
        let work_key = github_ticket_work_key(&id);
        let entry = state.lifecycles_mut().entry_or_create(id, now.clone());
        let mut observations = project_github_observations(
            entry,
            &ctx,
            CheckoutInspection::Partial {
                scope: "checkout:pass_sync".to_owned(),
            },
        );
        if let agent_supervisor_domain::lifecycle::Observation::Fresh {
            value:
                agent_supervisor_domain::lifecycle::ObservedSession::Live {
                    ref terminal_id, ..
                },
            ..
        } = observations.session
        {
            let already_bound = entry.lifecycle.session().terminal_id() == Some(terminal_id);
            let matches_execution = managed_bindings
                .get(&work_key)
                .is_some_and(|bound| bound == terminal_id.as_str());
            if !already_bound && !matches_execution {
                observations.session = agent_supervisor_domain::lifecycle::Observation::fresh(
                    agent_supervisor_domain::lifecycle::ObservedSession::Absent,
                    now.clone(),
                );
            }
        }
        absorb_observations(entry, &observations, now);
    }
    state.lifecycles_mut().compact(now, &retention);
}

#[must_use]
pub fn lifecycle_capacity_workloads(
    state: &MachineState,
    active_works: &mut BTreeSet<String>,
) -> Vec<Workload> {
    let mut workloads = Vec::new();
    for entry in state.lifecycles().items().values() {
        if !entry.lifecycle.consumes_capacity() {
            continue;
        }
        let work_id = github_ticket_work_key(entry.lifecycle.id());
        if state.planning().executions.contains_key(&work_id) {
            continue;
        }
        if active_works.insert(work_id.clone()) {
            workloads.push(Workload {
                work_id,
                repository: Some(entry.lifecycle.id().repository().id().clone()),
                active_slots: 1,
                manual_slots: 0,
                provider_pool: None,
            });
        }
    }
    workloads
}

/// Executes one locked unified GitHub lifecycle pass end-to-end.
///
/// Collects tri-state observations, reconciles all discovered GitHub work items via
/// `reconcile_batch`, persists durable intentions and outcomes atomically in `state.json`,
/// releases `RunLock`, and runs optional `self_update`.
///
/// # Errors
/// Returns [`RunError`] if locking, source collection, persistence, or clock validation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "injects explicit store, sources, checkout inspector, execution port, and self-update"
)]
pub fn run_github_lifecycle_pass(
    store: &StateStore,
    now: &Timestamp,
    herdr_source: &dyn HerdrSource,
    github_source: &dyn AdapterSource,
    checkout_inspector: &dyn CheckoutInspector,
    execution_port: &dyn LifecycleExecutionPort,
    policy: &PlanPolicy,
    config: &LifecyclePassConfig,
    self_update: Option<(&SelfUpdateRunConfig, Option<&dyn SelfUpdateRunner>)>,
) -> Result<GithubLifecyclePassOutcome, RunError> {
    let lock = match store.try_acquire_run_lock().map_err(RunError::Store)? {
        RunLockAcquisition::Acquired(lock) => lock,
        RunLockAcquisition::Busy => {
            return Ok(GithubLifecyclePassOutcome {
                report: BatchExecutionReport::default(),
                self_update: None,
            });
        }
    };

    if crate::control::is_paused(store.paths()).map_err(RunError::Store)? {
        lock.release().map_err(RunError::Store)?;
        return Ok(GithubLifecyclePassOutcome {
            report: BatchExecutionReport::default(),
            self_update: None,
        });
    }

    let mut state = load_and_advance_state(&lock, store.mode(), now)?;
    let batch_inputs = collect_github_batch_inputs(
        &mut state,
        now,
        herdr_source,
        github_source,
        checkout_inspector,
        policy,
        config,
    )?;
    let report = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &batch_inputs,
        execution_port,
        config,
        now,
    )?;
    lock.release().map_err(RunError::Store)?;

    let self_update_report = run_optional_self_update(store, self_update);
    Ok(GithubLifecyclePassOutcome {
        report,
        self_update: self_update_report,
    })
}

fn load_and_advance_state(
    lock: &agent_supervisor_store::store::RunLock,
    mode: RunMode,
    now: &Timestamp,
) -> Result<MachineState, RunError> {
    let mut state = lock
        .load_state()
        .map_err(RunError::Store)?
        .unwrap_or_else(|| MachineState::empty(mode, now.clone()));
    if now < state.updated_at() {
        return Err(RunError::ClockRegression {
            previous: state.updated_at().clone(),
            current: now.clone(),
        });
    }
    state.set_updated_at(now.clone()).map_err(RunError::Store)?;
    Ok(state)
}

fn collect_github_batch_inputs(
    state: &mut MachineState,
    now: &Timestamp,
    herdr_source: &dyn HerdrSource,
    github_source: &dyn AdapterSource,
    checkout_inspector: &dyn CheckoutInspector,
    policy: &PlanPolicy,
    config: &LifecyclePassConfig,
) -> Result<Vec<BatchItemInput>, RunError> {
    let (herdr_snapshot, active_worktrees) = herdr_source
        .read_snapshot_with_worktrees()
        .map_err(RunError::Herdr)?;
    let github_result =
        github_source.collect_with_memory(state.adapter_memory(AdapterId::Github), now.clone())?;
    let degraded = DegradedScopes::from_adapter_result(&github_result);
    state.upsert_adapter(github_result.clone());
    state.set_live_adapters(std::slice::from_ref(&github_result));

    let mut work_items: BTreeSet<WorkItemId> = state
        .lifecycles()
        .items()
        .values()
        .map(|entry| entry.lifecycle.id().clone())
        .collect();
    for ticket in github_result.tickets() {
        if let Some(id) = github_work_item_id(ticket, state.lifecycles()) {
            work_items.insert(id);
        }
    }

    let ctx = GithubObservationContext {
        github_adapter: Some(&github_result),
        degraded: Some(&degraded),
        include_issues: github_source
            .github_scope()
            .is_none_or(|(_, include_issues)| include_issues),
        herdr: &herdr_snapshot,
        active_worktrees: &active_worktrees,
        policy,
        now,
        stale_budget_secs: config.retention.observation_stale_budget_secs,
    };

    let mut batch_inputs = Vec::with_capacity(work_items.len());
    for id in work_items {
        let entry = state
            .lifecycles_mut()
            .entry_or_create(id.clone(), now.clone())
            .clone();
        let expected_branch = entry
            .lifecycle
            .pull_request()
            .published()
            .and_then(|pr| pr.source_branch().map(|b| b.as_str().to_owned()))
            .unwrap_or_else(|| default_github_branch(&id));
        let expected_head = match entry.lifecycle.pull_request() {
            PullRequestLifecycle::Open { pr, .. } => Some(pr.head_sha()),
            PullRequestLifecycle::None
            | PullRequestLifecycle::MergedInEpoch { .. }
            | PullRequestLifecycle::ClosedInEpoch { .. } => None,
        };
        let checkout = checkout_inspector.inspect(&id, &expected_branch, expected_head);
        let observations = project_github_observations(&entry, &ctx, checkout);
        batch_inputs.push(BatchItemInput {
            work_item_id: id,
            observations: Ok(observations),
            expected_branch,
            decision_id: None,
        });
    }
    Ok(batch_inputs)
}

fn run_optional_self_update(
    store: &StateStore,
    self_update: Option<(&SelfUpdateRunConfig, Option<&dyn SelfUpdateRunner>)>,
) -> Option<SelfUpdateReport> {
    if store.mode() != RunMode::Live {
        return None;
    }
    let (update_config, runner) = self_update?;
    match crate::self_update::try_acquire_lock(store.paths()) {
        Ok(crate::self_update::SelfUpdateLockAcquisition::Acquired(update_lock)) => {
            let result = runner.map_or_else(
                || crate::self_update::run(update_config),
                |runner| crate::self_update::run_with_runner(update_config, runner),
            );
            let _ = update_lock.release();
            Some(result)
        }
        Ok(crate::self_update::SelfUpdateLockAcquisition::Busy) | Err(_) => None,
    }
}
