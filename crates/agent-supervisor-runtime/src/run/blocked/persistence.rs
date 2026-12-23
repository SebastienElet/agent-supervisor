use super::{BLOCKED_STATE_FILE_NAME, BlockedTrackerState, RunError, fs, io};
use agent_supervisor_store::store::{StatePaths, StoreError};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const BLOCKED_TEMP_PREFIX: &str = ".blocked.json.tmp.";
const MAX_TEMP_FILE_ATTEMPTS: usize = 64;
static BLOCKED_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
#[must_use]
pub fn blocked_state_path(paths: &StatePaths) -> PathBuf {
    paths.state_dir().join(BLOCKED_STATE_FILE_NAME)
}

pub(in crate::run) fn load_blocked_state(
    paths: &StatePaths,
) -> Result<Option<BlockedTrackerState>, RunError> {
    cleanup_temp_files_in_dir(paths.state_dir(), BLOCKED_TEMP_PREFIX).map_err(RunError::Store)?;
    read_blocked_state(paths)
}

/// Reads the persisted blocked-work tracker state if present, without cleaning temporary files.
///
/// # Errors
/// Returns [`RunError`] if reading or parsing `blocked.json` fails.
pub fn read_blocked_state(paths: &StatePaths) -> Result<Option<BlockedTrackerState>, RunError> {
    let path = blocked_state_path(paths);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RunError::Store(io_err(
                "read blocked state file",
                &path,
                source,
            )));
        }
    };
    let state: BlockedTrackerState = serde_json::from_slice(&bytes).map_err(|source| {
        RunError::Store(StoreError::InvalidJson {
            path: path.display().to_string(),
            source,
        })
    })?;
    if state.mode() != paths.mode() {
        return Err(RunError::Store(StoreError::ModeMismatch {
            expected: paths.mode(),
            found: state.mode(),
        }));
    }
    Ok(Some(state))
}

pub(in crate::run) fn save_blocked_state(
    paths: &StatePaths,
    state: &BlockedTrackerState,
) -> Result<(), RunError> {
    if state.mode() != paths.mode() {
        return Err(RunError::Store(StoreError::ModeMismatch {
            expected: paths.mode(),
            found: state.mode(),
        }));
    }
    let target_path = blocked_state_path(paths);
    let mut payload = serde_json::to_vec_pretty(state).map_err(|source| {
        RunError::Store(StoreError::InvalidJson {
            path: target_path.display().to_string(),
            source,
        })
    })?;
    payload.push(b'\n');

    fs::create_dir_all(paths.state_dir()).map_err(|source| {
        RunError::Store(io_err("create state directory", paths.state_dir(), source))
    })?;
    let temp_path = write_synced_temp_file(paths.state_dir(), BLOCKED_TEMP_PREFIX, &payload)
        .map_err(RunError::Store)?;
    rename_and_sync_dir(&temp_path, &target_path).map_err(RunError::Store)
}

fn io_err(operation: &'static str, path: &Path, source: io::Error) -> StoreError {
    StoreError::Io {
        operation,
        path: path.display().to_string(),
        source,
    }
}

fn create_unique_temp_file(dir: &Path, prefix: &str) -> Result<(PathBuf, File), StoreError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let seq = BLOCKED_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{prefix}{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(io_err("create blocked temp file", &candidate, source)),
        }
    }
    Err(io_err(
        "allocate unique blocked temp file",
        dir,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted unique temporary filename attempts",
        ),
    ))
}

fn write_synced_temp_file(dir: &Path, prefix: &str, payload: &[u8]) -> Result<PathBuf, StoreError> {
    let (temp_path, mut file) = create_unique_temp_file(dir, prefix)?;
    if let Err(source) = file.write_all(payload) {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(io_err("write blocked temp file", &temp_path, source));
    }
    if let Err(source) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(io_err("sync blocked temp file", &temp_path, source));
    }
    drop(file);
    Ok(temp_path)
}

fn rename_and_sync_dir(temp_path: &Path, target_path: &Path) -> Result<(), StoreError> {
    if let Err(source) = fs::rename(temp_path, target_path) {
        let _ = fs::remove_file(temp_path);
        return Err(io_err(
            "rename blocked temp file into place",
            target_path,
            source,
        ));
    }
    if let Some(parent) = target_path.parent() {
        let dir =
            File::open(parent).map_err(|source| io_err("open parent directory", parent, source))?;
        dir.sync_all()
            .map_err(|source| io_err("sync parent directory", parent, source))?;
    }
    Ok(())
}

fn cleanup_temp_files_in_dir(dir: &Path, prefix: &str) -> Result<(), StoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(io_err(
                "scan directory for stale blocked temp files",
                dir,
                source,
            ));
        }
    };
    for entry_res in entries {
        let entry = entry_res.map_err(|source| io_err("read directory entry", dir, source))?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.starts_with(prefix) {
            continue;
        }
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_err("remove stale blocked temp file", &path, source)),
        }
    }
    Ok(())
}
