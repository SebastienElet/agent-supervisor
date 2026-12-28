use std::time::Duration;

use agent_supervisor_store::{outcome_metrics::AutonomousOutcomeMetrics, store::MachineState};

use super::{PassInputs, RunError, RunPassOptions, SessionEventsPassReport};
use crate::loop_detection::LoopDetectionReport;

pub(super) fn evaluate_advisories(
    state: &mut MachineState,
    inputs: &PassInputs,
    planned: &crate::plan::Plan,
    session_events: Option<&SessionEventsPassReport>,
    had_partial_reads: bool,
    options: RunPassOptions<'_>,
) -> Result<
    (
        Option<LoopDetectionReport>,
        Option<AutonomousOutcomeMetrics>,
    ),
    RunError,
> {
    let loop_warnings = evaluate_loop_detection(state, inputs, planned, session_events, options)?;
    let outcome_metrics = crate::outcome_metrics::evaluate_pass(
        state,
        &inputs.herdr_snapshot,
        &inputs.now,
        planned,
        options.planning,
        had_partial_reads,
        options.outcome_metrics,
    );
    Ok((loop_warnings, outcome_metrics))
}

fn evaluate_loop_detection(
    state: &mut MachineState,
    inputs: &PassInputs,
    planned: &crate::plan::Plan,
    session_events: Option<&SessionEventsPassReport>,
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
