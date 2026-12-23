use super::RunError;
use crate::{
    state::Timestamp,
    store::{DecisionRecord, DecisionStatus, DecisionTransition, MachineState},
};
use agent_supervisor_planning::wakeup;
pub use agent_supervisor_planning::wakeup::{
    DEFAULT_DEBOUNCE_INTERVAL, DEFAULT_DEBOUNCE_INTERVAL_SECS, DEFAULT_HOURLY_WINDOW,
    DEFAULT_HOURLY_WINDOW_SECS, DEFAULT_MAX_WAKEUPS_PER_HOUR, UtcOffset, WakeupBlockReason,
    WakeupDeferral, WakeupGate, WakeupPolicy, WindowTimezone,
};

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
