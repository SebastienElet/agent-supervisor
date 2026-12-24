use agent_supervisor_store::store::{DecisionId, DecisionRecord, MachineState};

use crate::run::RunError;

pub(in crate::run::dispatch) fn has_unverified_submission(
    state: &MachineState,
    candidate: &agent_supervisor_planning::Candidate,
    terminal_id: &str,
) -> bool {
    let decision_unverified = DecisionId::parse(&candidate.id)
        .ok()
        .and_then(|id| state.active_decision(&id))
        .is_some_and(DecisionRecord::has_unverified_direct_submission);
    let execution_unverified = state
        .planning()
        .executions
        .get(&candidate.work_id)
        .is_some_and(|execution| {
            execution.terminal_id == terminal_id && execution.submitted && !execution.verified
        });
    decision_unverified || execution_unverified
}

pub(in crate::run::dispatch) fn record_submission(
    state: &mut MachineState,
    candidate_id: &str,
) -> Result<(), RunError> {
    if let Ok(id) = DecisionId::parse(candidate_id)
        && state.active_decision(&id).is_some()
    {
        state
            .record_direct_submission(&id)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(in crate::run::dispatch) fn verify_submission(
    state: &mut MachineState,
    candidate_id: &str,
) -> Result<(), RunError> {
    if let Ok(id) = DecisionId::parse(candidate_id)
        && state.active_decision(&id).is_some()
    {
        state
            .verify_direct_submission(&id)
            .map_err(RunError::Store)?;
    }
    Ok(())
}
