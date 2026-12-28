use std::{
    fs::{self, File},
    io::{self, Seek, SeekFrom, Write},
    path::Path,
};

use serde::de::DeserializeOwned;

use crate::atomic_fs;

use super::{MachineState, StatePaths, StoreError};

pub(super) fn io_err(operation: &'static str, path: &Path, source: io::Error) -> StoreError {
    atomic_fs::io_err(operation, path, source).into()
}

pub(super) fn create_dir_all_checked(path: &Path) -> Result<(), StoreError> {
    atomic_fs::create_dir_all(path).map_err(Into::into)
}

pub(super) fn ensure_layout_for(paths: &StatePaths) -> Result<(), StoreError> {
    create_dir_all_checked(paths.state_dir())?;
    Ok(())
}

pub(super) fn write_lock_metadata(file: &mut File, lock_path: &Path) -> Result<(), StoreError> {
    file.set_len(0)
        .map_err(|source| io_err("truncate lock file", lock_path, source))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|source| io_err("seek lock file", lock_path, source))?;
    writeln!(file, "pid={}", std::process::id())
        .map_err(|source| io_err("write lock metadata", lock_path, source))?;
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

pub(super) fn read_blocked_for<T: DeserializeOwned>(
    paths: &StatePaths,
) -> Result<Option<T>, StoreError> {
    read_json_file(&paths.blocked_file(), "read blocked state file")
}
