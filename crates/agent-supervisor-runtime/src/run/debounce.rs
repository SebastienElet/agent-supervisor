use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::wakeup::{self, WakeupGate, WakeupPolicy};
use agent_supervisor_store::store::{
    DecisionRecord, DecisionStatus, DecisionTransition, MachineState,
};

use super::RunError;

pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 2 * 60;
pub const DEFAULT_POLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS);

/// Extracts distinct wake-up timestamps from persisted sent transitions.
///
/// # Errors
/// Returns an error if a persisted timestamp cannot be decomposed.
pub fn extract_wakeup_timestamps(state: &MachineState) -> Result<Vec<Timestamp>, RunError> {
    let history = state
        .decisions()
        .iter()
        .chain(state.history())
        .flat_map(DecisionRecord::transitions)
        .filter(|transition| transition.to() == DecisionStatus::Sent)
        .map(DecisionTransition::at);
    Ok(wakeup::distinct_wakeup_timestamps(history)?)
}

/// Evaluates the wake-up gate against supplied history.
///
/// # Errors
/// Returns an error for invalid timestamps or clock regression.
pub fn evaluate_wakeup_gate(
    now: &Timestamp,
    history: &[Timestamp],
    policy: &WakeupPolicy,
) -> Result<WakeupGate, RunError> {
    Ok(wakeup::evaluate_wakeup_gate(now, history, policy)?)
}

/// Checks whether the timestamp falls inside the configured window.
///
/// # Errors
/// Returns an error for invalid timestamps.
pub fn is_within_weekday_window(at: &Timestamp, policy: &WakeupPolicy) -> Result<bool, RunError> {
    Ok(wakeup::is_within_weekday_window(at, policy)?)
}

/// Evaluates the wake-up gate directly against persisted state history.
///
/// # Errors
/// Returns [`RunError`] if state timestamps fail decomposition or exceed `now`.
pub fn evaluate_state_wakeup_gate(
    state: &MachineState,
    now: &Timestamp,
    policy: &WakeupPolicy,
) -> Result<WakeupGate, RunError> {
    let history = extract_wakeup_timestamps(state)?;
    evaluate_wakeup_gate(now, &history, policy)
}
