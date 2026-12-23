use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    state::{MAX_SESSION_EVENT_BYTES, SessionEventRecord},
    store::{StatePaths, StoreError},
};

pub const SESSION_EVENTS_DIR_NAME: &str = "session-events";
pub const MAX_SPOOL_FILES_PER_PASS: usize = 256;

const SESSION_EVENT_TEMP_PREFIX: &str = ".event.tmp.";
const MAX_TEMP_FILE_ATTEMPTS: usize = 64;

static EVENT_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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
    StoreError::Io {
        operation,
        path: path.display().to_string(),
        source,
    }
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
    fs::create_dir_all(dir).map_err(|source| io_err("create session-events directory", dir, source))
}

fn create_unique_temp_file(dir: &Path) -> Result<(PathBuf, File), StoreError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let seq = EVENT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{SESSION_EVENT_TEMP_PREFIX}{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(io_err("create session event temp file", &candidate, source));
            }
        }
    }
    Err(io_err(
        "allocate unique session event temp file",
        dir,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted unique temporary filename attempts",
        ),
    ))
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

    let (temp_path, mut file) = create_unique_temp_file(&dir)?;
    let publish_result = (|| {
        file.write_all(&payload)
            .map_err(|source| io_err("write session event temp file", &temp_path, source))?;
        file.sync_all()
            .map_err(|source| io_err("sync session event temp file", &temp_path, source))?;
        match fs::hard_link(&temp_path, &target) {
            Ok(()) => Ok(SpoolWriteOutcome::Written(target.clone())),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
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
                    Ok(SpoolWriteOutcome::Duplicate(target.clone()))
                } else {
                    Err(StoreError::InvalidCombination {
                        reason: "conflicting session event already exists for event_id",
                    })
                }
            }
            Err(source) => Err(io_err("publish session event", &target, source)),
        }
    })();
    drop(file);
    let _ = fs::remove_file(&temp_path);
    let outcome = publish_result?;
    if matches!(outcome, SpoolWriteOutcome::Written(_)) {
        let dir_handle =
            File::open(&dir).map_err(|source| io_err("open session-events dir", &dir, source))?;
        dir_handle
            .sync_all()
            .map_err(|source| io_err("sync session-events dir", &dir, source))?;
    }
    Ok(outcome)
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

    match fs::read_dir(&dir) {
        Ok(entries) => {
            for entry_res in entries {
                let entry = entry_res
                    .map_err(|source| io_err("scan session-events temp files", &dir, source))?;
                let file_name = entry.file_name();
                if !file_name
                    .to_string_lossy()
                    .starts_with(SESSION_EVENT_TEMP_PREFIX)
                {
                    continue;
                }
                let path = entry.path();
                match fs::remove_file(&path) {
                    Ok(()) => touched = true,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(io_err(
                            "remove stale session event temp file",
                            &path,
                            source,
                        ));
                    }
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(io_err("read session-events dir for cleanup", &dir, source)),
    }

    if touched {
        let dir_handle =
            File::open(&dir).map_err(|source| io_err("open session-events dir", &dir, source))?;
        dir_handle
            .sync_all()
            .map_err(|source| io_err("sync session-events dir", &dir, source))?;
    }
    Ok(())
}
