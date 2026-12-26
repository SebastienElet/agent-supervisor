use super::{
    AdapterSource, DispatchSources, HerdrSource, PassInputs, RunCounters, RunError, RunPassOptions,
    RunReport, RunStatus, WakeupDispatcher,
    advisories::{evaluate_advisories, evaluate_worktree_overlaps},
    blocked, classify_pending_decisions, collect_inputs, dispatch_deliveries, locked_busy_report,
    pending_decision_ids, personal, planning, prepare_pass, queue_new_decisions,
};
use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_store::store::{
    MachineState, RunLock, RunLockAcquisition, RunMode, StateStore,
};
use std::collections::BTreeMap;
use std::io::Write as _;

use crate::{loop_detection::LoopDetectionReport, worktree_overlaps::WorktreeOverlapReport};

/// Executes one locked supervisor pass with explicit options, persisting observations and state.
///
/// # Errors
/// Returns [`RunError`] on lock/store I/O errors, collection, planning, validation, or delivery
/// failures.
pub fn execute_run_pass(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let mut planning_policy = options.planning.clone();
    planning_policy.wakeup = *options.policy;
    let options = RunPassOptions {
        planning: &planning_policy,
        ..options
    };
    let mode = store.mode();
    let state_path = store.paths().state_file().display().to_string();

    let lock = match store.try_acquire_run_lock().map_err(RunError::Store)? {
        RunLockAcquisition::Acquired(lock) => lock,
        RunLockAcquisition::Busy => return Ok(locked_busy_report(mode, now, state_path)),
    };

    let result = if crate::control::is_paused(store.paths()).map_err(RunError::Store)? {
        let mut report = locked_busy_report(mode, now.clone(), state_path);
        report.status = RunStatus::Paused;
        Ok(report)
    } else {
        execute_locked_pass(
            &lock,
            now.clone(),
            herdr,
            adapters,
            codexbar,
            dispatcher,
            options,
        )
    };
    if let Err(error) = crate::observations::record_pass(&lock, store, &now, &result) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "run: could not persist inspection observations: {error}"
        );
    }
    if result.is_ok() {
        lock.release().map_err(RunError::Store)?;
    }
    result
}

pub(super) fn execute_locked_pass(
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

    let mut report = match previous_state {
        None => initialize_baseline_pass(lock, pass_inputs, options)?,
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
        )?,
    };
    if mode == RunMode::Live
        && let Some(self_update) = options.self_update
    {
        report.self_update = Some(crate::self_update::run(self_update));
    }
    Ok(report)
}

pub(super) fn initialize_baseline_pass(
    lock: &RunLock,
    inputs: PassInputs,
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
    track_cleanup(&mut baseline, options.cleanup);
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
        blocked_decisions,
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
    track_cleanup(&mut state, options.cleanup);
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
    track_cleanup(&mut state, options.cleanup);
    if inputs.mode == RunMode::Live {
        prepared.planned = super::provider_circuits::recover_live_pass(
            lock,
            &mut state,
            &inputs,
            dispatcher,
            options.planning,
        )?;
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
    let (justified_pending, deferred_count) = classify_pending_decisions(
        &state,
        lock.paths(),
        &inputs.degraded,
        &inputs.herdr_snapshot,
        options.planning,
    )?;
    persist_diff_pass(lock, &mut state, &prepared, &inputs, options)?;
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
    let observed_herdr = dispatch.herdr.as_ref().unwrap_or(&inputs.herdr_snapshot);
    merge_herdr_partial_errors(&mut partial_errors, dispatch.herdr.as_ref());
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

#[expect(
    clippy::too_many_arguments,
    reason = "delegates pass delivery and records non-launching human steps from the effective plan"
)]
fn dispatch_and_record_human_steps(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    prepared_plan: &crate::plan::Plan,
    justified_pending: &[agent_supervisor_store::store::DecisionRecord],
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<super::DispatchResult, RunError> {
    let dispatch = dispatch_deliveries(
        lock,
        state,
        inputs,
        justified_pending,
        sources,
        dispatcher,
        options,
    )?;
    if inputs.mode == RunMode::Live
        && !crate::control::is_paused(lock.paths()).map_err(RunError::Store)?
    {
        dispatcher.record_human_steps(
            lock,
            state,
            dispatch.plan.as_ref().unwrap_or(prepared_plan),
            justified_pending,
            options.planning,
            &inputs.now,
        )?;
    }
    Ok(dispatch)
}

fn track_cleanup(state: &mut MachineState, cleanup: Option<&crate::cleanup::CleanupConfig>) {
    if let Some(cleanup) = cleanup {
        crate::cleanup::track(state, cleanup);
    }
}

fn merge_herdr_partial_errors(
    partial_errors: &mut Vec<agent_supervisor_domain::PartialError>,
    fresh: Option<&agent_supervisor_process::herdr::HerdrSnapshot>,
) {
    for err in fresh
        .into_iter()
        .flat_map(agent_supervisor_process::herdr::HerdrSnapshot::partial_errors)
    {
        if !partial_errors.contains(err) {
            partial_errors.push(err.clone());
        }
    }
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

pub(super) fn publish_incidents(
    lock: &RunLock,
    state: &mut MachineState,
    options: RunPassOptions<'_>,
) -> Result<(), RunError> {
    if let Some(config) = options.incidents.filter(|_| lock.mode() == RunMode::Live) {
        crate::incidents::publish_checkpoint(
            lock,
            state,
            config,
            options.planning,
            &agent_supervisor_forge::incidents::GithubIssues {
                commands: &agent_supervisor_process::command::SystemJsonCommandRunner {
                    timeout: std::time::Duration::from_secs(20),
                },
            },
        )
        .map_err(|message| RunError::SourceConfig { message })?;
    }
    Ok(())
}

pub(super) fn record_incidents(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    options: RunPassOptions<'_>,
    planned: &crate::plan::Plan,
    session_events: Option<&super::SessionEventsPassReport>,
    had_partial_reads: bool,
) -> Result<
    (
        Option<LoopDetectionReport>,
        Option<agent_supervisor_store::outcome_metrics::AutonomousOutcomeMetrics>,
    ),
    RunError,
> {
    inputs.collect_incidents(state, planned)?;
    lock.save_state(state).map_err(RunError::Store)?;
    publish_incidents(lock, state, options)?;
    evaluate_advisories(
        state,
        inputs,
        planned,
        session_events,
        had_partial_reads,
        options,
    )
}

fn persist_baseline(
    lock: &RunLock,
    baseline: &mut MachineState,
    consumed_session_events: &[std::path::PathBuf],
    blocked_baseline: &blocked::BlockedTrackerState,
    inputs: &PassInputs,
    options: RunPassOptions<'_>,
) -> Result<Option<WorktreeOverlapReport>, RunError> {
    lock.save_state(baseline).map_err(RunError::Store)?;
    super::session_events::acknowledge_after_commit(
        lock.paths(),
        consumed_session_events,
        options.session_events,
    )?;
    publish_incidents(lock, baseline, options)?;
    blocked::save_blocked_state(lock, blocked_baseline)?;
    Ok(evaluate_worktree_overlaps(lock, inputs, options))
}

fn persist_diff_pass(
    lock: &RunLock,
    state: &mut MachineState,
    prepared: &super::PreparedPass,
    inputs: &PassInputs,
    options: RunPassOptions<'_>,
) -> Result<(), RunError> {
    for record in &prepared.recovered_handled {
        lock.write_handled_record(record).map_err(RunError::Store)?;
    }
    lock.save_state(state).map_err(RunError::Store)?;
    crate::control::acknowledge(lock.paths(), &prepared.applied_controls)
        .map_err(RunError::Store)?;
    super::session_events::acknowledge_after_commit(
        lock.paths(),
        &prepared.consumed_session_events,
        options.session_events,
    )?;
    blocked::save_blocked_state(lock, &prepared.blocked_state)?;
    if let Some(cleanup) = options.cleanup {
        crate::cleanup::run_with_unresolved(
            lock,
            state,
            cleanup,
            inputs.herdr_snapshot.unresolved_workspaces(),
        )?;
    }
    Ok(())
}
