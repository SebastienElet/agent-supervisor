use super::{
    AdapterSource, DispatchSources, HerdrSource, PassInputs, RunCounters, RunError, RunPassOptions,
    RunReport, RunStatus, WakeupDispatcher, blocked, classify_pending_decisions, collect_inputs,
    dispatch_deliveries, pending_decision_ids, personal, planning, prepare_pass,
    queue_new_decisions,
};
use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_store::store::{
    MachineState, RunLock, RunLockAcquisition, RunMode, StateStore,
};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::time::Duration;

use crate::{
    loop_detection::LoopDetectionReport,
    worktree_overlaps::{WorktreeOverlapReport, WorktreeSummaryCache, inspect_worktrees},
};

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
#[must_use]
pub const fn locked_busy_report(mode: RunMode, now: Timestamp, state_path: String) -> RunReport {
    RunReport {
        preview: false,
        plan: None,
        mode,
        status: RunStatus::LockedBusy,
        evaluated_at: now,
        state_path,
        counters: RunCounters {
            events_detected: 0,
            decisions_needed: 0,
            decisions_created: 0,
            decisions_obsoleted: 0,
            decisions_deferred: 0,
            wakeups: 0,
        },
        herdr: None,
        route: None,
        rate_limit_skipped: false,
        partial_errors: Vec::new(),
        new_events: Vec::new(),
        created_decisions: Vec::new(),
        obsoleted_decisions: Vec::new(),
        pending_decisions: Vec::new(),
        sent_decisions: Vec::new(),
        active_issue_sessions: Vec::new(),
        observed_agents: Vec::new(),
        observed_adapters: Vec::new(),
        blocked_threshold_secs: None,
        webhook_deliveries: Vec::new(),
        eligible_decisions: Vec::new(),
        delivery_skipped: false,
        event_reasons: BTreeMap::new(),
        wakeup_deferral: None,
        budget_deferral: None,
        self_update: None,
        session_events: None,
        worktree_overlaps: None,
        loop_warnings: None,
    }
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
    if let Some(cleanup) = options.cleanup {
        crate::cleanup::track(&mut baseline, cleanup);
    }
    let blocked_ctx = inputs.blocked_context();
    let mut created_decisions = personal::enqueue_open_issues(
        &mut baseline,
        lock.paths(),
        &inputs.degraded,
        &inputs.now,
        inputs.herdr_snapshot.active_issue_sessions(),
        options.planning,
    )?;
    let (blocked_baseline, blocked_decisions) =
        blocked::baseline_state(inputs.mode, baseline.adapters(), &blocked_ctx)?;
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
    )?;
    crate::incidents::collect(&mut baseline, &inputs.herdr_snapshot, &inputs.now, &planned)
        .map_err(|message| RunError::SourceConfig { message })?;
    let loop_warnings = evaluate_loop_detection(
        &mut baseline,
        &inputs,
        &planned,
        prepared_session_events.report.as_ref(),
        options,
    )?;
    lock.save_state(&baseline).map_err(RunError::Store)?;
    super::session_events::acknowledge_after_commit(
        lock.paths(),
        &prepared_session_events.consumed,
        options.session_events,
    )?;
    publish_incidents(lock, &mut baseline, options)?;
    blocked::save_blocked_state(lock, &blocked_baseline)?;
    let worktree_overlaps = evaluate_worktree_overlaps(lock, &inputs, options);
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
        new_events: Vec::new(),
        created_decisions: created_decisions.clone(),
        obsoleted_decisions: Vec::new(),
        pending_decisions: created_decisions,
        sent_decisions: Vec::new(),
        active_issue_sessions: inputs.herdr_snapshot.active_issue_sessions().to_vec(),
        observed_agents: inputs.herdr_snapshot.agents().to_vec(),
        observed_adapters: inputs.adapter_results.clone(),
        blocked_threshold_secs: Some(inputs.blocked_config.threshold().as_secs()),
        webhook_deliveries: Vec::new(),
        eligible_decisions: Vec::new(),
        delivery_skipped: false,
        event_reasons: BTreeMap::new(),
        wakeup_deferral: None,
        budget_deferral: None,
        self_update: None,
        session_events: prepared_session_events.report,
        worktree_overlaps,
        loop_warnings,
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
    let partial_errors = inputs.partial_errors();
    let herdr_counters = inputs.herdr_snapshot.counters();
    if let Some(cleanup) = options.cleanup {
        crate::cleanup::track(&mut state, cleanup);
    }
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
    if let Some(cleanup) = options.cleanup {
        crate::cleanup::track(&mut state, cleanup);
    }
    if inputs.mode == RunMode::Live {
        prepared.planned = super::provider_circuits::recover_live_pass(
            lock,
            &mut state,
            &inputs,
            dispatcher,
            options.planning,
        )?;
    }
    let loop_warnings = record_incidents(
        lock,
        &mut state,
        &inputs,
        options,
        &prepared.planned,
        prepared.session_events_report.as_ref(),
    )?;
    let (justified_pending, deferred_count) = classify_pending_decisions(&state, &inputs.degraded);
    persist_diff_pass(
        lock,
        &mut state,
        &prepared.applied_controls,
        &prepared.consumed_session_events,
        &prepared.blocked_state,
        options,
    )?;
    let dispatch = dispatch_deliveries(
        lock,
        &mut state,
        &inputs,
        &justified_pending,
        sources,
        dispatcher,
        options,
    )?;
    let counters = RunCounters {
        events_detected: prepared.new_events.len(),
        decisions_needed: justified_pending.len(),
        decisions_created: prepared.created_decisions.len(),
        decisions_obsoleted: prepared.obsoleted_decisions.len(),
        decisions_deferred: deferred_count,
        wakeups: dispatch.wakeups,
    };
    let worktree_overlaps = evaluate_worktree_overlaps(lock, &inputs, options);
    let pending_decisions = pending_decision_ids(&state);
    let observed_herdr = dispatch.herdr.as_ref().unwrap_or(&inputs.herdr_snapshot);
    let eligible_decisions = justified_pending.iter().map(|r| r.id().clone()).collect();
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
        pending_decisions,
        sent_decisions: dispatch.sent_decisions,
        active_issue_sessions: observed_herdr.active_issue_sessions().to_vec(),
        observed_agents: observed_herdr.agents().to_vec(),
        observed_adapters: dispatch.adapters.unwrap_or(inputs.adapter_results),
        blocked_threshold_secs: Some(inputs.blocked_config.threshold().as_secs()),
        webhook_deliveries: dispatch.webhook_deliveries,
        eligible_decisions,
        delivery_skipped: dispatch.skipped,
        event_reasons: prepared.event_reasons,
        wakeup_deferral: dispatch.wakeup_deferral,
        budget_deferral: dispatch.budget_deferral,
        self_update: None,
        session_events: prepared.session_events_report,
        worktree_overlaps,
        loop_warnings,
    })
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
) -> Result<Option<LoopDetectionReport>, RunError> {
    crate::incidents::collect(state, &inputs.herdr_snapshot, &inputs.now, planned)
        .map_err(|message| RunError::SourceConfig { message })?;
    lock.save_state(state).map_err(RunError::Store)?;
    publish_incidents(lock, state, options)?;
    evaluate_loop_detection(state, inputs, planned, session_events, options)
}

fn persist_diff_pass(
    lock: &RunLock,
    state: &mut MachineState,
    applied_controls: &[agent_supervisor_store::store::DecisionId],
    consumed_session_events: &[std::path::PathBuf],
    blocked_state: &blocked::BlockedTrackerState,
    options: RunPassOptions<'_>,
) -> Result<(), RunError> {
    lock.save_state(state).map_err(RunError::Store)?;
    crate::control::acknowledge(lock.paths(), applied_controls).map_err(RunError::Store)?;
    super::session_events::acknowledge_after_commit(
        lock.paths(),
        consumed_session_events,
        options.session_events,
    )?;
    blocked::save_blocked_state(lock, blocked_state)?;
    if let Some(cleanup) = options.cleanup {
        crate::cleanup::run(lock, state, cleanup)?;
    }
    Ok(())
}

fn evaluate_worktree_overlaps(
    lock: &RunLock,
    inputs: &PassInputs,
    options: RunPassOptions<'_>,
) -> Option<WorktreeOverlapReport> {
    let config = options.worktree_overlaps.filter(|config| config.enabled)?;
    let mut cache = WorktreeSummaryCache::load(lock.paths());
    let report = inspect_worktrees(
        &inputs.active_worktrees,
        config,
        &mut cache,
        &inputs.now,
        Duration::from_secs(15),
    );
    if let Err(error) = lock.save_worktree_overlap_cache(&cache) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "run: could not persist worktree overlap cache: {error}"
        );
    }
    Some(report)
}

fn evaluate_loop_detection(
    state: &mut MachineState,
    inputs: &PassInputs,
    planned: &crate::plan::Plan,
    session_events: Option<&super::SessionEventsPassReport>,
    options: RunPassOptions<'_>,
) -> Result<Option<LoopDetectionReport>, RunError> {
    let Some(config) = options.loop_detection.filter(|config| config.enabled) else {
        return Ok(None);
    };
    let reconciled = session_events.map_or(&[][..], |report| report.reconciled.as_slice());
    crate::loop_detection::evaluate_pass(
        state,
        &inputs.herdr_snapshot,
        &inputs.active_worktrees,
        planned,
        reconciled,
        config,
        &inputs.now,
        Duration::from_secs(15),
    )
    .map(Some)
}
