use std::time::Duration;

use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_store::{
    session_events::SessionEventConfig,
    store::{MachineState, StateStore},
};

use super::{AdapterSource, HerdrSource, RunError, RunPolicies, RunReport, RunStatus};
use crate::worktree_overlaps::{WorktreeSummaryCache, inspect_worktrees};

/// Simulates collection, reconciliation and planning without durable writes or dispatch.
///
/// # Errors
/// Returns a run error for invalid state, failed reads, collection or planning.
pub fn preview_pass(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    policies: &RunPolicies,
) -> Result<RunReport, RunError> {
    preview_pass_with_session_events(
        store,
        now,
        herdr,
        adapters,
        codexbar,
        policies,
        SessionEventConfig::default(),
    )
}

/// Simulates collection, native session event reconciliation and planning without durable writes,
/// spool deletion, or dispatch.
///
/// # Errors
/// Returns a run error for invalid state, failed reads, collection or planning.
pub fn preview_pass_with_session_events(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    policies: &RunPolicies,
    session_events: SessionEventConfig,
) -> Result<RunReport, RunError> {
    let previous = store.load_state().map_err(RunError::Store)?;
    let inputs = super::collect_inputs(
        previous.as_ref(),
        store.mode(),
        now.clone(),
        store.paths().state_file().display().to_string(),
        herdr,
        adapters,
        codexbar,
        policies.blocked,
        Some(&policies.blocked_scope),
        &policies.planning,
    )?;
    let mut state = previous.unwrap_or_else(|| MachineState::empty(store.mode(), now.clone()));
    state.set_updated_at(now.clone()).map_err(RunError::Store)?;
    let mut policy = policies.planning.clone();
    policy.wakeup = policies.wakeup;
    let prepared =
        super::prepare_pass(&mut state, &inputs, store.paths(), &policy, session_events)?;
    let (justified, deferred) = super::classify_pending_decisions(
        &state,
        store.paths(),
        &inputs.degraded,
        &inputs.herdr_snapshot,
        &policy,
    )?;
    let gate = super::delivery_gate(
        &state,
        &inputs,
        &justified,
        store.paths(),
        super::RunPassOptions {
            planning: &policy,
            cleanup: None,
            incidents: None,
            self_update: None,
            worktree_overlaps: policies.worktree_overlaps.as_ref(),
            loop_detection: policies.loop_detection,
            outcome_metrics: policies.outcome_metrics,
            policy: &policies.wakeup,
            blocked_config: policies.blocked,
            blocked_scope: Some(&policies.blocked_scope),
            budget_policy: Some(&policies.budget),
            session_events,
        },
    )?;
    let budget_deferral = if justified.is_empty() {
        None
    } else {
        super::delivery::webhook_budget_deferral(&state, &now, codexbar, Some(&policies.budget))?
    };
    let planned = if gate.is_none() {
        super::verify_dispatch(
            &state,
            super::DispatchSources {
                herdr,
                adapters,
                codexbar,
            },
            &policy,
            &now,
            store.paths(),
            &justified,
            false,
        )?
        .plan
    } else {
        prepared.planned
    };

    let mut report = super::locked_busy_report(store.mode(), now, inputs.state_path.clone());
    report.preview = true;
    report.status = RunStatus::Evaluated;
    report.plan = Some(planned);
    report.new_events = prepared.new_events;
    report.created_decisions = prepared.created_decisions;
    report.obsoleted_decisions = prepared.obsoleted_decisions;
    report.pending_decisions = super::pending_decision_ids(&state);
    report.counters.events_detected = report.new_events.len();
    report.counters.decisions_created = report.created_decisions.len();
    report.counters.decisions_obsoleted = report.obsoleted_decisions.len();
    report.counters.decisions_needed = justified.len();
    report.counters.decisions_deferred = deferred;
    report.eligible_decisions = justified
        .iter()
        .map(|decision| decision.id().clone())
        .collect();
    report.wakeup_deferral = gate.and_then(|g| g.wakeup_deferral);
    report.budget_deferral = budget_deferral;
    report.session_events = prepared.session_events_report;
    report.event_reasons = prepared.event_reasons;
    populate_preview_inputs(&mut report, &inputs, &state);
    attach_preview_advisories(&mut report, store, &mut state, &inputs, &policy, policies)?;
    report.delivery_skipped = true;
    if crate::control::is_paused(store.paths()).map_err(RunError::Store)? {
        report.status = RunStatus::Paused;
    }
    Ok(report)
}

fn populate_preview_inputs(
    report: &mut RunReport,
    inputs: &super::PassInputs,
    state: &MachineState,
) {
    report.herdr = Some(inputs.herdr_snapshot.counters());
    report.active_issue_sessions = inputs.herdr_snapshot.active_issue_sessions().to_vec();
    report.observed_agents = inputs.herdr_snapshot.agents().to_vec();
    report.observed_adapters.clone_from(&inputs.adapter_results);
    report.scoped_repositories = Some(inputs.blocked_scope.repositories.clone());
    report.scoped_terminals = inputs.blocked_scope.matching_terminals(
        inputs.herdr_snapshot.agents(),
        &inputs.active_worktrees,
        &state.planning().executions,
    );
    report.partial_errors = inputs.partial_errors();
    report.rate_limit_skipped = inputs.rate_limit_skipped();
    report.route = Some(inputs.route_decision.clone());
}

fn attach_preview_advisories(
    report: &mut RunReport,
    store: &StateStore,
    state: &mut MachineState,
    inputs: &super::PassInputs,
    policy: &crate::plan::PlanPolicy,
    policies: &RunPolicies,
) -> Result<(), RunError> {
    report.worktree_overlaps = preview_worktree_overlaps(store, inputs, policies);
    report.loop_warnings = preview_loop_detection(
        state,
        inputs,
        report.plan.as_ref(),
        report.session_events.as_ref(),
        policies,
    )?;
    report.outcome_metrics = preview_outcome_metrics(state, inputs, report, policy, policies);
    Ok(())
}

fn preview_worktree_overlaps(
    store: &StateStore,
    inputs: &super::PassInputs,
    policies: &RunPolicies,
) -> Option<crate::worktree_overlaps::WorktreeOverlapReport> {
    let config = policies
        .worktree_overlaps
        .as_ref()
        .filter(|config| config.enabled)?;
    let mut cache = WorktreeSummaryCache::load(store.paths());
    Some(inspect_worktrees(
        &inputs.active_worktrees,
        config,
        &mut cache,
        &inputs.now,
        Duration::from_secs(15),
    ))
}

fn preview_loop_detection(
    state: &mut MachineState,
    inputs: &super::PassInputs,
    planned: Option<&crate::plan::Plan>,
    session_events: Option<&super::SessionEventsPassReport>,
    policies: &RunPolicies,
) -> Result<Option<crate::loop_detection::LoopDetectionReport>, RunError> {
    let Some(config) = policies.loop_detection.filter(|config| config.enabled) else {
        return Ok(None);
    };
    let Some(planned) = planned else {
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

fn preview_outcome_metrics(
    state: &mut MachineState,
    inputs: &super::PassInputs,
    report: &RunReport,
    policy: &crate::plan::PlanPolicy,
    policies: &RunPolicies,
) -> Option<agent_supervisor_store::outcome_metrics::AutonomousOutcomeMetrics> {
    let planned = report.plan.as_ref()?;
    crate::outcome_metrics::evaluate_pass(
        state,
        &inputs.herdr_snapshot,
        &inputs.now,
        planned,
        policy,
        !report.partial_errors.is_empty(),
        policies.outcome_metrics,
    )
}
