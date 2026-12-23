use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp, sha256};

use crate::{
    atomic_fs::{self, ExclusivePublish},
    claims::ClaimStore,
    store::{DecisionId, DecisionRecord, MachineState, StatePaths, StateStore, StoreError},
};

const PAUSED_TEMP_PREFIX: &str = ".paused.tmp.";
const REQUEST_TEMP_PREFIX: &str = ".request-";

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
        Ok(())
    } else {
        match fs::remove_file(&path) {
            Ok(()) => {
                atomic_fs::sync_dir(paths.state_dir())?;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(atomic_fs::io_err("remove pause marker", &path, source).into()),
        }
    }
}

#[must_use]
pub fn work_key(event: &EventId) -> String {
    match event {
        EventId::PullRequestHead { pr, .. }
        | EventId::CiRun { pr, .. }
        | EventId::Review { pr, .. }
        | EventId::Comment { pr, .. }
        | EventId::Task { pr, .. } => pr.to_string(),
        EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        } => format!("{tracker}:{ticket_id}"),
        EventId::Herdr { terminal_id, .. } => format!("herdr:{terminal_id}"),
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

/// Requests a fresh evaluation and delivery without bypassing existing leases.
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
    let ignored_path = store.paths().ignored_path(id);
    match fs::remove_file(&ignored_path) {
        Ok(()) => {
            atomic_fs::sync_dir(&store.paths().ignored_dir())?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => {
            Err(atomic_fs::io_err("remove ignored control marker", &ignored_path, source).into())
        }
    }
}

fn publish_request(dir: &Path, id: &DecisionId, payload: &[u8]) -> Result<(), StoreError> {
    let target = dir.join(id.as_str());
    match atomic_fs::publish_exclusive(dir, REQUEST_TEMP_PREFIX, &target, payload)? {
        ExclusivePublish::Published => Ok(()),
        ExclusivePublish::AlreadyExists => {
            let existing = fs::read(&target).map_err(|source| {
                atomic_fs::io_err("read pending control request", &target, source)
            })?;
            if existing == payload {
                Ok(())
            } else {
                Err(StoreError::InvalidCombination {
                    reason: "a different control request is already pending",
                })
            }
        }
    }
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

fn request_files(dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|entry| match entry {
                Ok(entry)
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(REQUEST_TEMP_PREFIX) =>
                {
                    None
                }
                Ok(entry) => Some(Ok(entry.path())),
                Err(source) => Some(Err(atomic_fs::io_err(
                    "read control directory entry",
                    dir,
                    source,
                )
                .into())),
            })
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(source) => Err(atomic_fs::io_err("read control directory", dir, source).into()),
    }
}

/// Applies persisted operator control markers (`ignored/` and `relaunch/`) to `state`.
///
/// Returns the decision identifiers of relaunch requests applied so the caller can acknowledge
/// them via [`acknowledge`] after persisting `state`.
///
/// # Errors
/// Returns [`StoreError`] on control marker read, validation, or state transition failure.
pub fn apply(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, StoreError> {
    let ignored = ignored(paths)?;
    let claims = ClaimStore::new(paths.clone());
    let ids: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| ignored.contains(&work_key(event)))
        })
        .map(|decision| decision.id().clone())
        .collect();
    for id in ids {
        if claims
            .read_lease(&id)
            .map_err(|_| StoreError::InvalidCombination {
                reason: "cannot inspect lease for ignore",
            })?
            .is_some()
        {
            continue;
        }
        state.mark_decision_obsolete(
            &id,
            now.clone(),
            NonEmptyText::parse("Ignored by operator").map_err(|_| StoreError::InvalidField {
                field: "reason",
                reason: "invalid operator reason",
            })?,
        )?;
    }
    let mut completed = Vec::new();
    for path in request_files(&paths.relaunch_dir())? {
        let id = DecisionId::parse(
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default(),
        )?;
        let Some(decision) = state.find_decision(&id).cloned() else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        if claims
            .read_lease(&id)
            .map_err(|_| StoreError::InvalidCombination {
                reason: "cannot inspect lease for relaunch",
            })?
            .is_some()
        {
            continue;
        }
        let requested = fs::read_to_string(&path)
            .map_err(|source| atomic_fs::io_err("read relaunch control marker", &path, source))?;
        let requested = Timestamp::parse(requested).map_err(|_| StoreError::InvalidField {
            field: "relaunch",
            reason: "invalid request timestamp",
        })?;
        let mut hash_input = id.to_string().into_bytes();
        hash_input.extend_from_slice(requested.as_str().as_bytes());
        let hash = sha256(&hash_input);
        let hash = hash
            .iter()
            .take(16)
            .fold(String::new(), |mut output, byte| {
                let _ = write!(output, "{byte:02x}");
                output
            });
        let next_id = DecisionId::parse(format!("relaunch-{hash}"))?;
        if state.find_decision(&next_id).is_none() {
            if decision.status().is_active() {
                state.mark_decision_obsolete(
                    &id,
                    now.clone(),
                    NonEmptyText::parse("Relaunched by operator").map_err(|_| {
                        StoreError::InvalidField {
                            field: "reason",
                            reason: "invalid operator reason",
                        }
                    })?,
                )?;
            }
            state.insert_pending_decision(DecisionRecord::new_pending(
                next_id,
                decision.kind().clone(),
                decision.event_ids().to_vec(),
                NonEmptyText::parse(format!("Operator relaunch: {}", decision.summary())).map_err(
                    |_| StoreError::InvalidField {
                        field: "reason",
                        reason: "invalid relaunch reason",
                    },
                )?,
                now.clone(),
            )?)?;
        }
        completed.push(id);
    }
    Ok(completed)
}

/// Removes applied relaunch control markers after the updated machine state is durable.
///
/// # Errors
/// Returns [`StoreError::Io`] if removing a marker or syncing `relaunch/` fails.
pub fn acknowledge(paths: &StatePaths, ids: &[DecisionId]) -> Result<(), StoreError> {
    if ids.is_empty() {
        return Ok(());
    }
    for id in ids {
        let path = paths.relaunch_path(id);
        atomic_fs::remove_file_if_present(&path)?;
    }
    atomic_fs::sync_dir(&paths.relaunch_dir())?;
    Ok(())
}
