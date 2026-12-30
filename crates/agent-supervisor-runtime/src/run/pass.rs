mod persist;
mod self_update;
pub(super) use persist::cleanup_finished_workspaces;
use persist::{persist_baseline, persist_diff_pass, run_github_lifecycle_stages};
use self_update::run_post_lock_self_update;

use super::{
    AdapterSource, DispatchSources, HerdrSource, PassInputs, RunCounters, RunError, RunPassOptions,
    RunPassOutcome, RunReport, RunStatus, WakeupDispatcher, blocked, collect_inputs,
    delivery::{self, classify_and_stamp_pending, dispatch_and_record_human_steps},
    locked_busy_report, pending_decision_ids, personal, planning, prepare_pass,
    queue_new_decisions,
};
use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_store::store::{
    MachineState, RunLock, RunLockAcquisition, RunMode, StateStore,
};
use std::collections::BTreeMap;
use std::io::Write as _;

use crate::{lifecycle::GithubLifecycleRuntime, self_update::SelfUpdateRunner};

const fn err_outcome(error: RunError) -> RunPassOutcome {
    RunPassOutcome {
        result: Err(error),
        self_update: None,
    }
}

fn resolve_completion_confirm_secs(
    github_lifecycle: Option<&GithubLifecycleRuntime<'_>>,
    dispatcher: &dyn WakeupDispatcher,
) -> u64 {
    github_lifecycle.map_or_else(
        || dispatcher.completion_confirm_secs(),
        |runtime| runtime.completion_confirm_secs,
    )
}

/// Executes one locked supervisor pass with an optional custom self-update runner, releasing
/// [`RunLock`] before executing any self-update under its own dedicated lock.
#[expect(
    clippy::too_many_arguments,
    reason = "injects runtime ports alongside pass options for deterministic testing"
)]
pub fn execute_run_pass_with_self_update_runner(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    self_update_runner: Option<&dyn SelfUpdateRunner>,
    options: RunPassOptions<'_>,
) -> RunPassOutcome {
    execute_run_pass_with_lifecycle(
        store,
        now,
        herdr,
        adapters,
        codexbar,
        dispatcher,
        self_update_runner,
        None,
        options,
    )
}

/// Executes one locked supervisor pass with optional custom self-update and unified GitHub
/// lifecycle runtime hooks, releasing [`RunLock`] before running any self-update.
#[expect(
    clippy::too_many_arguments,
    reason = "injects runtime ports alongside lifecycle and pass options for deterministic testing"
)]
pub fn execute_run_pass_with_lifecycle(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    self_update_runner: Option<&dyn SelfUpdateRunner>,
    github_lifecycle: Option<&GithubLifecycleRuntime<'_>>,
    options: RunPassOptions<'_>,
) -> RunPassOutcome {
    let mut planning_policy = options.planning.clone();
    planning_policy.wakeup = *options.policy;
    let options = RunPassOptions {
        planning: &planning_policy,
        ..options
    };
    let mode = store.mode();
    let state_path = store.paths().database_file().display().to_string();

    let lock = match store.try_acquire_run_lock().map_err(RunError::Store) {
        Ok(RunLockAcquisition::Acquired(lock)) => lock,
        Ok(RunLockAcquisition::Busy) => {
            return RunPassOutcome {
                result: Ok(locked_busy_report(mode, now, state_path)),
                self_update: None,
            };
        }
        Err(error) => return err_outcome(error),
    };

    let (mut outcome, paused) =
        match crate::control::is_paused(store.paths()).map_err(RunError::Store) {
            Ok(true) => {
                let mut report = locked_busy_report(mode, now.clone(), state_path);
                report.status = RunStatus::Paused;
                (
                    RunPassOutcome {
                        result: Ok(report),
                        self_update: None,
                    },
                    true,
                )
            }
            Ok(false) => (
                RunPassOutcome {
                    result: execute_locked_pass_core(
                        &lock,
                        now.clone(),
                        herdr,
                        adapters,
                        codexbar,
                        dispatcher,
                        github_lifecycle,
                        options,
                    ),
                    self_update: None,
                },
                false,
            ),
            Err(error) => (err_outcome(error), false),
        };
    let preserve_last_self_update =
        mode == RunMode::Live && options.self_update.is_some() && !paused;
    if let Err(error) = crate::observations::record_pass_with_self_update(
        &lock,
        store,
        &now,
        &outcome.result,
        None,
        preserve_last_self_update,
        dispatcher,
    ) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "run: could not persist inspection observations: {error}"
        );
    }
    if let Err(error) = lock.release().map_err(RunError::Store) {
        if outcome.result.is_ok() {
            outcome.result = Err(error);
        }
        return outcome;
    }

    let allow_self_update = !paused
        && mode == RunMode::Live
        && (outcome.result.is_ok()
            || outcome
                .result
                .as_ref()
                .is_err_and(RunError::is_wakeup_failure));
    if allow_self_update && let Some(config) = options.self_update {
        run_post_lock_self_update(
            store,
            &now,
            config,
            dispatcher,
            self_update_runner,
            &mut outcome,
        );
    }
    outcome
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads locked pass ports and optional lifecycle runtime into baseline or diff pass"
)]
fn execute_locked_pass_core(
    lock: &RunLock,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    github_lifecycle: Option<&GithubLifecycleRuntime<'_>>,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let mode = lock.mode();
    let state_path = lock.paths().database_file().display().to_string();
    let previous_state = lock.load_state().map_err(RunError::Store)?;
    let pass_inputs = collect_inputs(
        previous_state.as_ref(),
        mode,
        now,
        state_path,
        herdr,
        adapters,
        codexbar,
        options.blocked_config,
        options.blocked_scope,
        options.planning,
    )?;
    match previous_state {
        None => initialize_baseline_pass(lock, pass_inputs, dispatcher, github_lifecycle, options),
        Some(state) => evaluate_diff_pass(
            lock,
            state,
            pass_inputs,
            DispatchSources {
                herdr,
                adapters,
                codexbar,
            },
            dispatcher,
            github_lifecycle,
            options,
        ),
    }
}

pub(super) fn initialize_baseline_pass(
    lock: &RunLock,
    inputs: PassInputs,
    dispatcher: &dyn WakeupDispatcher,
    github_lifecycle: Option<&GithubLifecycleRuntime<'_>>,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let rate_limit_skipped = inputs.rate_limit_skipped();
    let partial_errors = inputs.partial_errors();
    let herdr_counters = inputs.herdr_snapshot.counters();
    let mut baseline = MachineState::empty(inputs.mode, inputs.now.clone());
    for result in &inputs.adapter_results {
        baseline.upsert_adapter(result.clone());
    }
    baseline.set_live_adapters(&inputs.adapter_results);
    let blocked_ctx = inputs.blocked_context();
    let _ = personal::reconcile_post_merge_validations(
        &mut baseline,
        &inputs.degraded,
        &inputs.now,
        options.planning,
    )?;
    let mut created_decisions = personal::enqueue_open_issues(
        &mut baseline,
        lock.paths(),
        &inputs.degraded,
        &inputs.now,
        &inputs.herdr_snapshot,
        options.planning,
    )?;
    let (blocked_baseline, blocked_decisions) = blocked::baseline_state(&baseline, &blocked_ctx)?;
    created_decisions.extend(queue_new_decisions(
        &mut baseline,
        blocked_decisions
            .into_iter()
            .filter(|decision| {
                !super::human::terminal_linear_stall(decision, &inputs, options.planning)
            })
            .collect(),
        lock.paths(),
        &mut BTreeMap::new(),
    )?);
    super::provider_circuits::reconcile_circuits(
        &mut baseline,
        &inputs.herdr_snapshot,
        options.planning,
        &inputs.now,
        &[],
    )?;
    planning::refresh_ignored(&mut baseline, &inputs.herdr_snapshot, lock.paths())?;
    let planned = planning::evaluate(
        &baseline,
        &inputs.herdr_snapshot,
        &inputs.route_decision,
        &inputs.degraded,
        options.planning,
        &inputs.now,
        lock.paths(),
    )?;
    persist_baseline(
        lock,
        &mut baseline,
        &blocked_baseline,
        &inputs,
        dispatcher,
        options,
        resolve_completion_confirm_secs(github_lifecycle, dispatcher),
    )?;
    let (github_lifecycle_shadow, github_lifecycle_pilot) = run_github_lifecycle_stages(
        lock,
        &mut baseline,
        &inputs.herdr_snapshot,
        &inputs,
        &planned,
        &[],
        github_lifecycle,
        options,
    )?;
    Ok(RunReport {
        preview: false,
        plan: Some(planned),
        mode: inputs.mode,
        status: RunStatus::BaselineInitialized,
        evaluated_at: inputs.now,
        state_path: inputs.state_path,
        counters: RunCounters {
            decisions_created: created_decisions.len(),
            decisions_needed: created_decisions.len(),
            ..RunCounters::default()
        },
        herdr: Some(herdr_counters),
        route: Some(inputs.route_decision),
        rate_limit_skipped,
        partial_errors,
        created_decisions: created_decisions.clone(),
        pending_decisions: created_decisions,
        active_issue_sessions: inputs.herdr_snapshot.active_issue_sessions().to_vec(),
        observed_agents: inputs.herdr_snapshot.agents().to_vec(),
        observed_adapters: inputs.adapter_results,
        blocked_threshold_secs: Some(inputs.blocked_config.threshold().as_secs()),
        github_lifecycle_shadow,
        github_lifecycle_pilot,
        ..locked_busy_report(inputs.mode, baseline.updated_at().clone(), String::new())
    })
}

pub(super) fn evaluate_diff_pass(
    lock: &RunLock,
    mut state: MachineState,
    inputs: PassInputs,
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    github_lifecycle: Option<&GithubLifecycleRuntime<'_>>,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let rate_limit_skipped = inputs.rate_limit_skipped();
    let mut partial_errors = inputs.partial_errors();
    let herdr_counters = inputs.herdr_snapshot.counters();
    state
        .set_updated_at(inputs.now.clone())
        .map_err(RunError::Store)?;
    let completion_confirm_secs = resolve_completion_confirm_secs(github_lifecycle, dispatcher);
    let mut prepared = prepare_live_or_dry_pass(
        lock,
        &mut state,
        &inputs,
        sources,
        dispatcher,
        options,
        completion_confirm_secs,
    )?;
    let (justified_pending, deferred_count) =
        classify_and_stamp_pending(&mut state, lock, &inputs, dispatcher, options)?;
    persist_diff_pass(
        lock,
        &mut state,
        &inputs,
        &prepared,
        options,
        completion_confirm_secs,
    )?;
    let dispatch = dispatch_and_record_human_steps(
        lock,
        &mut state,
        &inputs,
        &prepared.planned,
        &justified_pending,
        sources,
        dispatcher,
        options,
    )?;
    let observed_herdr = dispatch.herdr.as_ref().unwrap_or(&inputs.herdr_snapshot);
    let (github_lifecycle_shadow, github_lifecycle_pilot) = run_github_lifecycle_stages(
        lock,
        &mut state,
        observed_herdr,
        &inputs,
        dispatch.plan.as_ref().unwrap_or(&prepared.planned),
        &dispatch.sent_decisions,
        github_lifecycle,
        options,
    )?;
    prepared
        .obsoleted_decisions
        .extend(dispatch.obsoleted_decisions);
    let counters = diff_counters(
        &prepared,
        &justified_pending,
        deferred_count,
        dispatch.wakeups,
    );
    let effective_plan = dispatch.plan.unwrap_or(prepared.planned);
    super::inputs::merge_herdr_partial_errors(&mut partial_errors, dispatch.herdr.as_ref());
    for err in dispatch.partial_errors {
        if !partial_errors.contains(&err) {
            partial_errors.push(err);
        }
    }
    Ok(RunReport {
        preview: false,
        plan: Some(effective_plan),
        mode: inputs.mode,
        status: RunStatus::Evaluated,
        evaluated_at: inputs.now,
        state_path: inputs.state_path,
        counters,
        herdr: Some(herdr_counters),
        route: Some(inputs.route_decision),
        rate_limit_skipped,
        partial_errors,
        new_events: prepared.new_events,
        created_decisions: prepared.created_decisions,
        obsoleted_decisions: prepared.obsoleted_decisions,
        pending_decisions: pending_decision_ids(&state),
        sent_decisions: dispatch.sent_decisions,
        active_issue_sessions: observed_herdr.active_issue_sessions().to_vec(),
        observed_agents: observed_herdr.agents().to_vec(),
        observed_adapters: dispatch.adapters.unwrap_or(inputs.adapter_results),
        blocked_threshold_secs: Some(inputs.blocked_config.threshold().as_secs()),
        webhook_deliveries: dispatch.webhook_deliveries,
        blocked_webhooks: dispatch.blocked_webhooks,
        eligible_decisions: justified_pending.iter().map(|r| r.id().clone()).collect(),
        delivery_skipped: dispatch.skipped,
        event_reasons: prepared.event_reasons,
        wakeup_deferral: dispatch.wakeup_deferral,
        budget_deferral: dispatch.budget_deferral,
        self_update: None,
        github_lifecycle_shadow,
        github_lifecycle_pilot,
    })
}

fn prepare_live_or_dry_pass(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
    completion_confirm_secs: u64,
) -> Result<super::PreparedPass, RunError> {
    if inputs.mode == RunMode::Live {
        dispatcher.reconcile_worktree_collisions(lock, state, options.planning, &inputs.now)?;
    }
    let mut prepared = prepare_pass(
        state,
        inputs,
        lock.paths(),
        options.planning,
        completion_confirm_secs,
    )?;
    if inputs.mode == RunMode::Live {
        let recovered = super::provider_circuits::recover_live_pass(
            lock,
            state,
            inputs,
            dispatcher,
            sources.herdr,
            options.planning,
            completion_confirm_secs,
        );
        if recovered.is_err() {
            cleanup_finished_workspaces(lock, state, inputs, sources, options, None)?;
        }
        prepared.planned = recovered?;
    }
    Ok(prepared)
}

const fn diff_counters(
    prepared: &super::PreparedPass,
    justified_pending: &[agent_supervisor_store::store::DecisionRecord],
    deferred_count: usize,
    wakeups: usize,
) -> RunCounters {
    RunCounters {
        events_detected: prepared.new_events.len(),
        decisions_needed: justified_pending.len(),
        decisions_created: prepared.created_decisions.len(),
        decisions_obsoleted: prepared.obsoleted_decisions.len(),
        decisions_deferred: deferred_count,
        wakeups,
    }
}
