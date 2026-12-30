use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AgentStatus, DegradedScopes, Timestamp, elapsed_seconds,
    lifecycle::{
        Observation, ObservationCoverage, ObservedSession, PullRequestLifecycle, SessionLifecycle,
        WorkItemId, WorkItemObservations,
    },
};
use agent_supervisor_planning::Workload;
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::{
    lifecycle::{LifecycleEntry, LifecycleRetentionPolicy},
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
        CheckoutInspection, CheckoutInspector, GithubAdapterScope, GithubObservationContext,
        absorb_observations, expected_github_branch, github_ticket_work_key, github_work_item_id,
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
/// observations, confirms elapsed session completions, and applies bounded compaction.
#[expect(
    clippy::too_many_arguments,
    reason = "threads pass snapshot, scope, policy, clock, and confirmation window into lifecycle sync"
)]
pub(crate) fn sync_github_pass_lifecycles(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    active_worktrees: &[ActiveWorktree],
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
    github_scope: Option<&GithubAdapterScope>,
    policy: &PlanPolicy,
    now: &Timestamp,
    completion_confirm_secs: u64,
) {
    let Some(github_adapter) = state.adapter(AdapterId::Github).cloned() else {
        return;
    };
    let github_degraded = degraded.get(&AdapterId::Github);
    let retention = LifecycleRetentionPolicy::default();

    let work_items = collect_github_work_items(state, &github_adapter);
    if work_items.is_empty() {
        return;
    }

    let managed_bindings: BTreeMap<String, String> = state
        .planning()
        .executions
        .iter()
        .map(|(work, execution)| (work.clone(), execution.terminal_id.clone()))
        .collect();
    let legacy_confirmed = collect_legacy_confirmed_completions(state);
    let ctx = GithubObservationContext {
        github_adapter: Some(&github_adapter),
        degraded: github_degraded,
        include_issues: github_scope.is_none_or(|scope| scope.include_issues),
        scoped_repositories: github_scope.map(|scope| &scope.repositories),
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
        if let Observation::Fresh {
            value: ObservedSession::Live {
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
                observations.session = Observation::fresh(ObservedSession::Absent, now.clone());
            }
        }
        absorb_observations(entry, &observations, now);
        maybe_confirm_session_completion(
            entry,
            &observations,
            &legacy_confirmed,
            &work_key,
            completion_confirm_secs,
            now,
        );
    }
    state.lifecycles_mut().compact(now, &retention);
}

fn collect_legacy_confirmed_completions(state: &MachineState) -> BTreeMap<String, (String, u64)> {
    let mut confirmed = BTreeMap::new();
    for (work, execution) in &state.planning().executions {
        if let Some(completion) = &execution.completion
            && completion.confirmed
        {
            confirmed.insert(
                work.clone(),
                (execution.terminal_id.clone(), completion.completion_seq),
            );
        }
    }
    for (terminal, record) in &state.planning().session_cleanups {
        if !record.closed
            && let Some(completion) = record
                .retained
                .as_ref()
                .and_then(|retained| retained.completion.as_ref())
            && completion.confirmed
        {
            confirmed
                .entry(record.work_id.clone())
                .or_insert_with(|| (terminal.clone(), completion.completion_seq));
        }
    }
    confirmed
}

const fn is_complete_observation<T>(observation: &Observation<T>) -> bool {
    matches!(
        observation,
        Observation::Fresh { .. }
            | Observation::Retained {
                coverage: ObservationCoverage::Complete,
                ..
            }
    )
}

fn maybe_confirm_session_completion(
    entry: &mut LifecycleEntry,
    observations: &WorkItemObservations,
    legacy_confirmed: &BTreeMap<String, (String, u64)>,
    work_key: &str,
    completion_confirm_secs: u64,
    now: &Timestamp,
) {
    if !is_complete_observation(&observations.ticket)
        || !is_complete_observation(&observations.pull_request)
    {
        return;
    }
    let SessionLifecycle::CompletionPendingConfirmation {
        terminal_id,
        completion_seq,
        observed_at,
    } = entry.lifecycle.session().clone()
    else {
        return;
    };
    let still_matching_quiet = matches!(
        &observations.session,
        Observation::Fresh {
            value: ObservedSession::Live {
                terminal_id: live_terminal,
                status: AgentStatus::Idle | AgentStatus::Done,
                completion_seq: Some(live_seq),
                ..
            },
            ..
        } if live_terminal == &terminal_id && *live_seq == completion_seq
    );
    if !still_matching_quiet {
        return;
    }
    let window_elapsed =
        elapsed_seconds(&observed_at, now).is_some_and(|secs| secs >= completion_confirm_secs);
    let confirmed_in_legacy = legacy_confirmed
        .get(work_key)
        .is_some_and(|(tid, seq)| tid == terminal_id.as_str() && *seq == completion_seq);
    if window_elapsed || confirmed_in_legacy {
        let _ =
            entry
                .lifecycle
                .confirm_session_completion(&terminal_id, completion_seq, now.clone());
        entry.updated_at = now.clone();
    }
}

#[must_use]
pub(crate) fn lifecycle_capacity_workloads(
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

    let work_items = collect_github_work_items(state, &github_result);

    let scoped_repos = github_source.github_scope().map(|(repos, _)| {
        repos
            .iter()
            .map(|repo| repo.repository_id().clone())
            .collect::<BTreeSet<_>>()
    });
    let ctx = GithubObservationContext {
        github_adapter: Some(&github_result),
        degraded: Some(&degraded),
        include_issues: github_source
            .github_scope()
            .is_none_or(|(_, include_issues)| include_issues),
        scoped_repositories: scoped_repos.as_ref(),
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
        let expected_branch = expected_github_branch(&entry);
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

fn collect_github_work_items(
    state: &MachineState,
    github_adapter: &AdapterResult,
) -> BTreeSet<WorkItemId> {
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
    work_items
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
