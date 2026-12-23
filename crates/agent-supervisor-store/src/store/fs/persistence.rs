use std::{
    fs::{self, File},
    io::{self, Seek, SeekFrom, Write},
    path::Path,
};

use serde::{Serialize, de::DeserializeOwned};

use crate::atomic_fs;

use super::{
    BLOCKED_TEMP_PREFIX, DecisionId, HandledRecord, MachineState, STATE_TEMP_PREFIX, StatePaths,
    StoreError,
};

pub(super) fn io_err(operation: &'static str, path: &Path, source: io::Error) -> StoreError {
    atomic_fs::io_err(operation, path, source).into()
}

pub(super) fn create_dir_all_checked(path: &Path) -> Result<(), StoreError> {
    atomic_fs::create_dir_all(path).map_err(Into::into)
}

pub(super) fn ensure_layout_for(paths: &StatePaths) -> Result<(), StoreError> {
    create_dir_all_checked(paths.state_dir())?;
    create_dir_all_checked(paths.claims_dir())?;
    create_dir_all_checked(paths.handled_dir())?;
    Ok(())
}

pub(super) fn write_lock_metadata(file: &mut File, lock_path: &Path) -> Result<(), StoreError> {
    file.set_len(0)
        .map_err(|source| io_err("truncate lock file", lock_path, source))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|source| io_err("seek lock file", lock_path, source))?;
    writeln!(file, "pid={}", std::process::id())
        .map_err(|source| io_err("write lock metadata", lock_path, source))?;
    file.sync_all()
        .map_err(|source| io_err("sync lock file", lock_path, source))?;
    Ok(())
}

pub(super) fn load_state_for(paths: &StatePaths) -> Result<Option<MachineState>, StoreError> {
    let state_path = paths.state_file();
    let bytes = match fs::read(state_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err("read state file", state_path, source)),
    };

    let state: MachineState =
        serde_json::from_slice(&bytes).map_err(|source| StoreError::InvalidJson {
            path: state_path.display().to_string(),
            source,
        })?;
    if state.mode() != paths.mode() {
        return Err(StoreError::ModeMismatch {
            expected: paths.mode(),
            found: state.mode(),
        });
    }
    Ok(Some(state))
}

pub(super) fn read_handled_record_for(
    paths: &StatePaths,
    id: &DecisionId,
) -> Result<Option<HandledRecord>, StoreError> {
    let path = paths.handled_path(id);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err("read handled record", &path, source)),
    };
    let record: HandledRecord =
        serde_json::from_slice(&bytes).map_err(|source| StoreError::InvalidJson {
            path: path.display().to_string(),
            source,
        })?;
    if record.decision_id() != id {
        return Err(StoreError::InvalidCombination {
            reason: "handled record decision_id does not match filename",
        });
    }
    Ok(Some(record))
}

pub(super) fn read_json_file<T: DeserializeOwned>(
    path: &Path,
    operation: &'static str,
) -> Result<Option<T>, StoreError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err(operation, path, source)),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|source| StoreError::InvalidJson {
            path: path.display().to_string(),
            source,
        })
}

pub(super) fn load_observations_for<T: DeserializeOwned>(
    paths: &StatePaths,
) -> Result<Option<T>, StoreError> {
    read_json_file(&paths.observations_file(), "read observations file")
}

pub(super) fn save_observations_for<T: Serialize>(
    paths: &StatePaths,
    value: &T,
) -> Result<(), StoreError> {
    save_pretty_json(paths, &paths.observations_file(), STATE_TEMP_PREFIX, value)
}

pub(super) fn load_worktree_overlap_cache_for<T: DeserializeOwned>(
    paths: &StatePaths,
) -> Result<Option<T>, StoreError> {
    read_json_file(
        &paths.worktree_overlap_cache_file(),
        "read worktree overlap cache file",
    )
}

pub(super) fn save_worktree_overlap_cache_for<T: Serialize>(
    paths: &StatePaths,
    value: &T,
) -> Result<(), StoreError> {
    save_pretty_json(
        paths,
        &paths.worktree_overlap_cache_file(),
        STATE_TEMP_PREFIX,
        value,
    )
}

fn save_pretty_json<T: Serialize>(
    paths: &StatePaths,
    target: &Path,
    temp_prefix: &str,
    value: &T,
) -> Result<(), StoreError> {
    let payload = serde_json::to_vec_pretty(value).map_err(|source| StoreError::InvalidJson {
        path: target.display().to_string(),
        source,
    })?;
    atomic_fs::write_atomic(paths.state_dir(), temp_prefix, target, &payload)?;
    Ok(())
}

pub(super) fn read_blocked_for<T: DeserializeOwned>(
    paths: &StatePaths,
) -> Result<Option<T>, StoreError> {
    read_json_file(&paths.blocked_file(), "read blocked state file")
}

pub(super) fn load_blocked_for<T: DeserializeOwned>(
    paths: &StatePaths,
) -> Result<Option<T>, StoreError> {
    atomic_fs::cleanup_temp_files_in_dir(paths.state_dir(), BLOCKED_TEMP_PREFIX)?;
    read_blocked_for(paths)
}

pub(super) fn save_blocked_for<T: Serialize>(
    paths: &StatePaths,
    value: &T,
) -> Result<(), StoreError> {
    let target = paths.blocked_file();
    let mut payload =
        serde_json::to_vec_pretty(value).map_err(|source| StoreError::InvalidJson {
            path: target.display().to_string(),
            source,
        })?;
    payload.push(b'\n');
    atomic_fs::write_atomic(paths.state_dir(), BLOCKED_TEMP_PREFIX, &target, &payload)?;
    Ok(())
}
