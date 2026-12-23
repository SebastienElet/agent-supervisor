use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    path::PathBuf,
};

use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};
use agent_supervisor_store::{
    claims::ClaimStore,
    sha256,
    store::{DecisionId, DecisionRecord, MachineState, StatePaths, StateStore, StoreError},
};

fn io_error(source: io::Error) -> StoreError {
    StoreError::Io {
        operation: "access supervisor controls",
        path: "mode-scoped state directory".to_owned(),
        source,
    }
}

/// Reads the mode-scoped pause marker without acquiring a lock.
///
/// # Errors
/// Returns a store error when the marker cannot be inspected.
pub fn is_paused(paths: &StatePaths) -> Result<bool, StoreError> {
    paths
        .state_dir()
        .join("paused")
        .try_exists()
        .map_err(io_error)
}

/// Updates the mode-scoped pause marker.
///
/// # Errors
/// Returns a store error on filesystem failure.
pub fn set_paused(paths: &StatePaths, paused: bool) -> Result<(), StoreError> {
    let path = paths.state_dir().join("paused");
    if paused {
        fs::create_dir_all(paths.state_dir()).map_err(io_error)?;
        fs::write(path, []).map_err(io_error)
    } else {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(error)),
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
    let dir = store.paths().state_dir().join("ignored");
    fs::create_dir_all(&dir).map_err(io_error)?;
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
    publish_request(&dir, id, &payload)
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
    let dir = store.paths().state_dir().join("relaunch");
    fs::create_dir_all(&dir).map_err(io_error)?;
    publish_request(&dir, id, now.as_str().as_bytes())?;
    match fs::remove_file(store.paths().state_dir().join("ignored").join(id.as_str())) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn publish_request(
    dir: &std::path::Path,
    id: &DecisionId,
    payload: &[u8],
) -> Result<(), StoreError> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = dir.join(format!(".request-{}-{sequence}", std::process::id()));
    let target = dir.join(id.as_str());
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(io_error)?;
    let result = (|| {
        file.write_all(payload).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        match fs::hard_link(&temporary, &target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if fs::read(&target).map_err(io_error)? == payload {
                    Ok(())
                } else {
                    Err(StoreError::InvalidCombination {
                        reason: "a different control request is already pending",
                    })
                }
            }
            Err(error) => Err(io_error(error)),
        }
    })();
    drop(file);
    let cleanup = fs::remove_file(temporary).map_err(io_error);
    result.and(cleanup)?;
    fs::File::open(dir)
        .and_then(|directory| directory.sync_all())
        .map_err(io_error)
}

/// Reads all suppressed work keys persisted under the mode-scoped `ignored/` directory.
///
/// # Errors
/// Returns a store error on filesystem or JSON failure.
pub fn ignored(paths: &StatePaths) -> Result<BTreeSet<String>, StoreError> {
    let mut ignored = BTreeSet::new();
    for path in files(paths, "ignored")? {
        let payload = fs::read(&path).map_err(io_error)?;
        let keys: Vec<String> =
            serde_json::from_slice(&payload).map_err(|source| StoreError::InvalidJson {
                path: path.display().to_string(),
                source,
            })?;
        ignored.extend(keys);
    }
    Ok(ignored)
}

fn files(paths: &StatePaths, name: &str) -> Result<Vec<PathBuf>, StoreError> {
    match fs::read_dir(paths.state_dir().join(name)) {
        Ok(entries) => entries
            .filter_map(|entry| match entry {
                Ok(entry) if entry.file_name().to_string_lossy().starts_with(".request-") => None,
                Ok(entry) => Some(Ok(entry.path())),
                Err(error) => Some(Err(io_error(error))),
            })
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(io_error(error)),
    }
}

pub(crate) fn apply(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
) -> Result<Vec<PathBuf>, StoreError> {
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
    for path in files(paths, "relaunch")? {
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
        let requested = fs::read_to_string(&path).map_err(io_error)?;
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
        completed.push(path);
    }
    Ok(completed)
}

pub(crate) fn acknowledge(paths: Vec<PathBuf>) -> Result<(), StoreError> {
    for path in paths {
        fs::remove_file(path).map_err(io_error)?;
    }
    Ok(())
}
