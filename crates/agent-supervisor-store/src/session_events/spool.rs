use std::{
    fs, io,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{MAX_SESSION_EVENT_BYTES, SessionEventRecord};

use crate::{
    atomic_fs::{self, ExclusivePublish},
    store::{StatePaths, StoreError},
};

pub const SESSION_EVENTS_DIR_NAME: &str = "session-events";
pub const MAX_SPOOL_FILES_PER_PASS: usize = 256;

const SESSION_EVENT_TEMP_PREFIX: &str = ".event.tmp.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpoolWriteOutcome {
    Written(PathBuf),
    Duplicate(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpoolContent {
    Valid(SessionEventRecord),
    Malformed { reason: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolEntry {
    pub path: PathBuf,
    pub content: SpoolContent,
}

fn io_err(operation: &'static str, path: &Path, source: io::Error) -> StoreError {
    atomic_fs::io_err(operation, path, source).into()
}

fn ensure_non_symlink_dir(dir: &Path) -> Result<(), StoreError> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(StoreError::InvalidCombination {
                reason: "session-events path must be a regular directory, not a symlink",
            });
        }
        return Ok(());
    }
    atomic_fs::create_dir_all(dir).map_err(Into::into)
}

/// Atomically persists a validated bounded [`SessionEventRecord`] into `<state_dir>/session-events/`.
///
/// Replaying the exact same record bytes for the same `event_id` returns
/// [`SpoolWriteOutcome::Duplicate`]. Attempting to reuse an `event_id` with different content fails
/// closed without overwriting the existing file.
///
/// # Errors
/// Returns [`StoreError`] on size bound overflow, symlink refusal, conflict, or filesystem failure.
pub fn write_record(
    paths: &StatePaths,
    record: &SessionEventRecord,
) -> Result<SpoolWriteOutcome, StoreError> {
    let dir = paths.session_events_dir();
    ensure_non_symlink_dir(&dir)?;

    let mut payload = serde_json::to_vec(record).map_err(|source| StoreError::InvalidJson {
        path: dir.display().to_string(),
        source,
    })?;
    payload.push(b'\n');
    if payload.len() > MAX_SESSION_EVENT_BYTES {
        return Err(StoreError::InvalidField {
            field: "session_event",
            reason: "serialized session event exceeds 2048-byte bound",
        });
    }

    let target = dir.join(format!("{}.json", record.event_id()));
    if let Ok(meta) = fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(StoreError::InvalidCombination {
                reason: "session event target path must be a regular file",
            });
        }
        let existing =
            fs::read(&target).map_err(|source| io_err("read existing event", &target, source))?;
        return if existing == payload {
            Ok(SpoolWriteOutcome::Duplicate(target))
        } else {
            Err(StoreError::InvalidCombination {
                reason: "conflicting session event already exists for event_id",
            })
        };
    }

    match atomic_fs::publish_exclusive(&dir, SESSION_EVENT_TEMP_PREFIX, &target, &payload)? {
        ExclusivePublish::Published => Ok(SpoolWriteOutcome::Written(target)),
        ExclusivePublish::AlreadyExists => {
            let meta = fs::symlink_metadata(&target)
                .map_err(|source| io_err("inspect existing event", &target, source))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(StoreError::InvalidCombination {
                    reason: "session event target path must be a regular file",
                });
            }
            let existing = fs::read(&target)
                .map_err(|source| io_err("read existing event", &target, source))?;
            if existing == payload {
                Ok(SpoolWriteOutcome::Duplicate(target))
            } else {
                Err(StoreError::InvalidCombination {
                    reason: "conflicting session event already exists for event_id",
                })
            }
        }
    }
}

/// Reads up to [`MAX_SPOOL_FILES_PER_PASS`] spool files in deterministic filename order without
/// mutating disk. Missing `session-events/` directories return an empty list.
///
/// # Errors
/// Returns [`StoreError`] only if the `session-events` directory itself cannot be inspected or is
/// a symlink. Individual malformed, oversized, or symlinked spool entries are classified as
/// [`SpoolContent::Malformed`] so they cannot crash or stall the periodic pass.
pub fn read_spool(paths: &StatePaths) -> Result<Vec<SpoolEntry>, StoreError> {
    let dir = paths.session_events_dir();
    match fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(StoreError::InvalidCombination {
                    reason: "session-events path must be a regular directory, not a symlink",
                });
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(io_err("inspect session-events dir", &dir, source)),
    }

    let entries = fs::read_dir(&dir)
        .map_err(|source| io_err("read session-events directory", &dir, source))?;
    let mut paths_sorted = Vec::new();
    for entry_res in entries {
        let entry =
            entry_res.map_err(|source| io_err("read session-events entry", &dir, source))?;
        let file_name = entry.file_name();
        if file_name.to_string_lossy().starts_with('.') {
            continue;
        }
        paths_sorted.push(entry.path());
    }
    paths_sorted.sort();
    paths_sorted.truncate(MAX_SPOOL_FILES_PER_PASS);

    let mut result = Vec::with_capacity(paths_sorted.len());
    for path in paths_sorted {
        let content = read_single_spool_file(&path);
        result.push(SpoolEntry { path, content });
    }
    Ok(result)
}

fn read_single_spool_file(path: &Path) -> SpoolContent {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return SpoolContent::Malformed {
            reason: "unreadable spool entry metadata",
        };
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return SpoolContent::Malformed {
            reason: "spool entry is not a regular file",
        };
    }
    if meta.len() > u64::try_from(MAX_SESSION_EVENT_BYTES).unwrap_or(u64::MAX) {
        return SpoolContent::Malformed {
            reason: "spool entry exceeds 2048-byte limit",
        };
    }
    let Ok(bytes) = fs::read(path) else {
        return SpoolContent::Malformed {
            reason: "unreadable spool entry",
        };
    };
    if bytes.len() > MAX_SESSION_EVENT_BYTES {
        return SpoolContent::Malformed {
            reason: "spool entry exceeds 2048-byte limit",
        };
    }
    serde_json::from_slice::<SessionEventRecord>(&bytes).map_or(
        SpoolContent::Malformed {
            reason: "invalid session event JSON or schema",
        },
        SpoolContent::Valid,
    )
}

/// Removes consumed spool files and stale temporary files after durable state commit.
///
/// # Errors
/// Returns [`StoreError`] if directory cleanup or parent sync fails.
pub fn acknowledge_spool(paths: &StatePaths, consumed: &[PathBuf]) -> Result<(), StoreError> {
    let dir = paths.session_events_dir();
    let mut touched = false;
    for path in consumed {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() || meta.file_type().is_symlink() => {
                match fs::remove_file(path) {
                    Ok(()) => touched = true,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(io_err("remove consumed session event", path, source));
                    }
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_err("inspect consumed session event", path, source)),
        }
    }

    let cleaned = atomic_fs::cleanup_temp_files_in_dir(&dir, SESSION_EVENT_TEMP_PREFIX)?;
    if touched || cleaned > 0 {
        atomic_fs::sync_dir(&dir)?;
    }
    Ok(())
}
