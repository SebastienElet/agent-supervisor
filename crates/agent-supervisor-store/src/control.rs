mod apply;
mod markers;
mod review;

use std::{collections::BTreeSet, fs, io};

use agent_supervisor_domain::{EventId, EventSubject, Timestamp};

use crate::{
    atomic_fs,
    store::{DecisionId, StatePaths, StateStore, StoreError},
};

use markers::{acknowledge_markers, clear_ignored_marker, publish_request, request_files};

pub use apply::apply;
pub(crate) use review::validate_review_answer;
pub use review::{
    MAX_REVIEW_ANSWER_BYTES, REVIEWER_QUESTION_WAIT_REASON, continue_direct_review,
    validate_direct_review_continuation_target,
};

const PAUSED_TEMP_PREFIX: &str = ".paused.tmp.";

/// Reads the mode-scoped pause marker without acquiring a lock.
///
/// # Errors
/// Returns a store error when the marker cannot be inspected.
pub fn is_paused(paths: &StatePaths) -> Result<bool, StoreError> {
    let path = paths.paused_file();
    path.try_exists()
        .map_err(|source| atomic_fs::io_err("check pause marker", &path, source).into())
}

/// Updates the mode-scoped pause marker.
///
/// # Errors
/// Returns a store error on filesystem failure.
pub fn set_paused(paths: &StatePaths, paused: bool) -> Result<(), StoreError> {
    let path = paths.paused_file();
    if paused {
        atomic_fs::write_atomic(paths.state_dir(), PAUSED_TEMP_PREFIX, &path, &[])?;
        return Ok(());
    }
    match fs::remove_file(&path) {
        Ok(()) => {
            atomic_fs::sync_dir(paths.state_dir())?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(atomic_fs::io_err("remove pause marker", &path, source).into()),
    }
}

#[must_use]
pub fn work_key(event: &EventId) -> String {
    match event.subject() {
        EventSubject::PullRequest(pr) => pr.to_string(),
        EventSubject::Ticket { tracker, ticket_id } => format!("{tracker}:{ticket_id}"),
        EventSubject::Herdr { terminal_id, .. } => format!("herdr:{terminal_id}"),
    }
}

/// Requests suppression of the selected work item on subsequent passes.
///
/// # Errors
/// Returns a store error for missing decisions, invalid state, or filesystem failure.
pub fn ignore(store: &StateStore, id: &DecisionId) -> Result<(), StoreError> {
    let state = store
        .load_state()?
        .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?;
    let decision = state
        .find_decision(id)
        .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?;
    let payload = serde_json::to_vec(
        &decision
            .event_ids()
            .iter()
            .map(work_key)
            .collect::<Vec<_>>(),
    )
    .map_err(|source| StoreError::InvalidJson {
        path: "ignored item".to_owned(),
        source,
    })?;
    publish_request(&store.paths().ignored_dir(), id, &payload)
}

/// Requests a fresh evaluation and delivery.
///
/// # Errors
/// Returns a store error for missing decisions, duplicate requests, or filesystem failure.
pub fn relaunch(store: &StateStore, id: &DecisionId, now: &Timestamp) -> Result<(), StoreError> {
    let state = store
        .load_state()?
        .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?;
    if state.find_decision(id).is_none() {
        return Err(StoreError::DecisionNotFound { id: id.to_string() });
    }
    publish_request(&store.paths().relaunch_dir(), id, now.as_str().as_bytes())?;
    clear_ignored_marker(store.paths(), id)
}

/// Reads all suppressed work keys persisted under the mode-scoped `ignored/` directory.
///
/// # Errors
/// Returns a store error on filesystem or JSON failure.
pub fn ignored(paths: &StatePaths) -> Result<BTreeSet<String>, StoreError> {
    let mut ignored = BTreeSet::new();
    for path in request_files(&paths.ignored_dir())? {
        let payload = fs::read(&path)
            .map_err(|source| atomic_fs::io_err("read ignored control marker", &path, source))?;
        let keys: Vec<String> =
            serde_json::from_slice(&payload).map_err(|source| StoreError::InvalidJson {
                path: path.display().to_string(),
                source,
            })?;
        ignored.extend(keys);
    }
    Ok(ignored)
}

/// Removes applied relaunch and review-continuation control markers after the updated machine
/// state is durable.
///
/// # Errors
/// Returns [`StoreError::Io`] if removing a marker or syncing control directories fails.
pub fn acknowledge(paths: &StatePaths, ids: &[DecisionId]) -> Result<(), StoreError> {
    if ids.is_empty() {
        return Ok(());
    }
    acknowledge_markers(&paths.relaunch_dir(), ids, "check relaunch directory")?;
    review::acknowledge_review_continuations(paths, ids)?;
    Ok(())
}
