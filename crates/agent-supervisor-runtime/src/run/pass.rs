mod persist;
pub(super) use persist::{cleanup_finished_workspaces, record_incidents};
use persist::{persist_baseline, persist_diff_pass};

use super::{
    AdapterSource, DispatchSources, HerdrSource, PassInputs, RunCounters, RunError, RunPassOptions,
    RunPassOutcome, RunReport, RunStatus, WakeupDispatcher,
    advisories::{self, evaluate_advisories, evaluate_worktree_overlaps},
    blocked, collect_inputs,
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

use crate::self_update::{SelfUpdateReport, SelfUpdateRunConfig, SelfUpdateRunner};

const fn err_outcome(error: RunError) -> RunPassOutcome {
    RunPassOutcome {
        result: Err(error),
        self_update: None,
    }
}

/// Executes one locked supervisor pass with an optional custom self-update runner, returning both
/// the pass result and any self-update outcome executed under the run lock.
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
    let mut planning_policy = options.planning.clone();
    planning_policy.wakeup = *options.policy;
    let options = RunPassOptions {
        planning: &planning_policy,
        ..options
    };
    let mode = store.mode();
    let state_path = store.paths().state_file().display().to_string();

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

    let mut outcome = match crate::control::is_paused(store.paths()).map_err(RunError::Store) {
        Ok(true) => {
            let mut report = locked_busy_report(mode, now.clone(), state_path);
            report.status = RunStatus::Paused;
            RunPassOutcome {
                result: Ok(report),
                self_update: None,
            }
        }
        Ok(false) => execute_locked_pass(
            &lock,
            now.clone(),
            herdr,
            adapters,
            codexbar,
            dispatcher,
            self_update_runner,
            options,
        ),
        Err(error) => err_outcome(error),
    };
    if let Err(error) = crate::observations::record_pass_with_self_update(
        &lock,
        store,
        &now,
        &outcome.result,
        outcome.self_update.as_ref(),
        dispatcher,
    ) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "run: could not persist inspection observations: {error}"
        );
    }
    if outcome.result.is_ok()
        && let Err(error) = lock.release().map_err(RunError::Store)
    {
        outcome.result = Err(error);
    }
    outcome
}

#[expect(
    clippy::too_many_arguments,
    reason = "executes locked pass with runtime ports and optional self-update runner"
)]
pub(super) fn execute_locked_pass(
    lock: &RunLock,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    self_update_runner: Option<&dyn SelfUpdateRunner>,
    options: RunPassOptions<'_>,
) -> RunPassOutcome {
    let mode = lock.mode();
    match execute_locked_pass_core(lock, now, herdr, adapters, codexbar, dispatcher, options) {
        Ok(mut report) => {
            match run_self_update_if_allowed(lock, mode, options.self_update, self_update_runner) {
                Ok(self_update) => {
                    report.self_update.clone_from(&self_update);
                    RunPassOutcome {
                        result: Ok(report),
                        self_update,
                    }
                }
                Err(error) => err_outcome(error),
            }
        }
        Err(error) => {
            let self_update = if error.is_wakeup_failure() {
                run_self_update_if_allowed(lock, mode, options.self_update, self_update_runner)
                    .ok()
                    .flatten()
            } else {
                None
            };
            RunPassOutcome {
                result: Err(error),
                self_update,
            }
        }
    }
}

fn execute_locked_pass_core(
    lock: &RunLock,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let mode = lock.mode();
    let state_path = lock.paths().state_file().display().to_string();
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
        None => initialize_baseline_pass(lock, pass_inputs, dispatcher, options),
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
            options,
        ),
    }
}

fn run_self_update_if_allowed(
    lock: &RunLock,
    mode: RunMode,
    config: Option<&SelfUpdateRunConfig>,
    runner: Option<&dyn SelfUpdateRunner>,
) -> Result<Option<SelfUpdateReport>, RunError> {
    let Some(config) = config.filter(|_| mode == RunMode::Live) else {
        return Ok(None);
    };
    if crate::control::is_paused(lock.paths()).map_err(RunError::Store)? {
        return Ok(None);
    }
    Ok(Some(runner.map_or_else(
        || crate::self_update::run(config),
        |runner| crate::self_update::run_with_runner(config, runner),
    )))
}

pub(super) fn initialize_baseline_pass(
    lock: &RunLock,
    inputs: PassInputs,
    dispatcher: &dyn WakeupDispatcher,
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
    let prepared_session_events = super::provider_circuits::ingest_baseline_session_events(
        &mut baseline,
        &inputs.herdr_snapshot,
        lock.paths(),
        &inputs.now,
        options.session_events,
        options.planning,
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
    inputs.collect_incidents(&mut baseline, &planned)?;
    let (loop_warnings, outcome_metrics) = evaluate_advisories(
        &mut baseline,
        &inputs,
        &planned,
        prepared_session_events.report.as_ref(),
        !partial_errors.is_empty(),
        options,
    )?;
    let worktree_overlaps = persist_baseline(
        lock,
        &mut baseline,
        &prepared_session_events.consumed,
        &blocked_baseline,
        &inputs,
        dispatcher,
        options,
    )?;
    let scoped_terminals = inputs.scoped_terminals(inputs.herdr_snapshot.agents(), &baseline);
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
        scoped_terminals,
        scoped_repositories: Some(inputs.blocked_scope.repositories),
        session_events: prepared_session_events.report,
        worktree_overlaps,
        loop_warnings,
        outcome_metrics,
        ..locked_busy_report(inputs.mode, baseline.updated_at().clone(), String::new())
    })
}

pub(super) fn evaluate_diff_pass(
    lock: &RunLock,
    mut state: MachineState,
    inputs: PassInputs,
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let rate_limit_skipped = inputs.rate_limit_skipped();
    let mut partial_errors = inputs.partial_errors();
    let herdr_counters = inputs.herdr_snapshot.counters();
    state
        .set_updated_at(inputs.now.clone())
        .map_err(RunError::Store)?;
    let mut prepared = prepare_pass(
        &mut state,
        &inputs,
        lock.paths(),
        options.planning,
        options.session_events,
    )?;
    if inputs.mode == RunMode::Live {
        let recovered = super::provider_circuits::recover_live_pass(
            lock,
            &mut state,
            &inputs,
            dispatcher,
            sources.herdr,
            options.planning,
        );
        if recovered.is_err() {
            cleanup_finished_workspaces(lock, &mut state, &inputs, sources, options, None)?;
        }
        prepared.planned = recovered?;
    }
    let (loop_warnings, outcome_metrics) = record_incidents(
        lock,
        &mut state,
        &inputs,
        options,
        &prepared.planned,
        prepared.session_events_report.as_ref(),
        !partial_errors.is_empty(),
    )?;
    let (justified_pending, deferred_count) =
        classify_and_stamp_pending(&mut state, lock, &inputs, dispatcher, options)?;
    persist_diff_pass(lock, &state, &prepared, options)?;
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
    prepared
        .obsoleted_decisions
        .extend(dispatch.obsoleted_decisions);
    let counters = diff_counters(
        &prepared,
        &justified_pending,
        deferred_count,
        dispatch.wakeups,
    );
    let worktree_overlaps = evaluate_worktree_overlaps(lock, &inputs, options);
    super::inputs::merge_herdr_partial_errors(&mut partial_errors, dispatch.herdr.as_ref());
    let scoped_terminals = inputs.scoped_terminals(observed_herdr.agents(), &state);
    Ok(RunReport {
        preview: false,
        plan: Some(dispatch.plan.unwrap_or(prepared.planned)),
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
        scoped_terminals,
        scoped_repositories: Some(inputs.blocked_scope.repositories),
        webhook_deliveries: dispatch.webhook_deliveries,
        blocked_webhooks: dispatch.blocked_webhooks,
        eligible_decisions: justified_pending.iter().map(|r| r.id().clone()).collect(),
        delivery_skipped: dispatch.skipped,
        event_reasons: prepared.event_reasons,
        wakeup_deferral: dispatch.wakeup_deferral,
        budget_deferral: dispatch.budget_deferral,
        self_update: None,
        session_events: prepared.session_events_report,
        worktree_overlaps,
        loop_warnings,
        outcome_metrics,
    })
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
