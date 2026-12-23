use std::path::PathBuf;

use agent_supervisor_store::store::{
    RunLock, StatePaths, StoreError, load_blocked_file, read_blocked_file,
};

use super::{BlockedTrackerState, RunError};

#[must_use]
pub fn blocked_state_path(paths: &StatePaths) -> PathBuf {
    paths.blocked_file()
}

pub(in crate::run) fn load_blocked_state(
    paths: &StatePaths,
) -> Result<Option<BlockedTrackerState>, RunError> {
    let Some(state) = load_blocked_file::<BlockedTrackerState>(paths).map_err(RunError::Store)?
    else {
        return Ok(None);
    };
    validate_mode(paths, &state)?;
    Ok(Some(state))
}

/// Reads the persisted blocked-work tracker state if present, without cleaning temporary files.
///
/// # Errors
/// Returns [`RunError`] if reading or parsing `blocked.json` fails.
pub fn read_blocked_state(paths: &StatePaths) -> Result<Option<BlockedTrackerState>, RunError> {
    let Some(state) = read_blocked_file::<BlockedTrackerState>(paths).map_err(RunError::Store)?
    else {
        return Ok(None);
    };
    validate_mode(paths, &state)?;
    Ok(Some(state))
}

pub(in crate::run) fn save_blocked_state(
    lock: &RunLock,
    state: &BlockedTrackerState,
) -> Result<(), RunError> {
    lock.save_blocked_file(state.mode(), state)
        .map_err(RunError::Store)
}

fn validate_mode(paths: &StatePaths, state: &BlockedTrackerState) -> Result<(), RunError> {
    if state.mode() != paths.mode() {
        return Err(RunError::Store(StoreError::ModeMismatch {
            expected: paths.mode(),
            found: state.mode(),
        }));
    }
    Ok(())
}
