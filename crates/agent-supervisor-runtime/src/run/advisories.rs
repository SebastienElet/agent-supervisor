use agent_supervisor_store::{outcome_metrics::AutonomousOutcomeMetrics, store::MachineState};

use super::{PassInputs, RunPassOptions};

pub(super) fn evaluate_advisories(
    state: &mut MachineState,
    inputs: &PassInputs,
    planned: &crate::plan::Plan,
    had_partial_reads: bool,
    options: RunPassOptions<'_>,
) -> Option<AutonomousOutcomeMetrics> {
    crate::outcome_metrics::evaluate_pass(
        state,
        &inputs.herdr_snapshot,
        &inputs.now,
        planned,
        options.planning,
        had_partial_reads,
        options.outcome_metrics,
    )
}
