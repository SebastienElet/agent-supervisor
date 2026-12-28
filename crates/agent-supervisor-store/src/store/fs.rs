mod paths;
mod persistence;

pub use paths::{StatePaths, default_state_root, resolve_state_root};
use persistence::{
    create_dir_all_checked, ensure_layout_for, io_err, load_blocked_for, load_observations_for,
    load_state_for, read_blocked_for, save_blocked_for, save_observations_for, write_lock_metadata,
};

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
};

use serde::{Serialize, de::DeserializeOwned};

use crate::atomic_fs;

use super::{MachineState, RunMode, StoreError};

const STATE_TEMP_PREFIX: &str = ".state.json.tmp.";
const BLOCKED_TEMP_PREFIX: &str = ".blocked.json.tmp.";

/// Reads persisted observations from `observations.json` without acquiring a lock.
///
/// # Errors
/// Returns [`StoreError`] if reading or JSON deserialization fails.
pub fn load_observations<T: DeserializeOwned>(paths: &StatePaths) -> Result<Option<T>, StoreError> {
    load_observations_for(paths)
}

/// Reads persisted blocked-work state from `blocked.json` without cleaning stale temp files.
///
/// # Errors
/// Returns [`StoreError`] if reading or JSON deserialization fails.
pub fn read_blocked_file<T: DeserializeOwned>(paths: &StatePaths) -> Result<Option<T>, StoreError> {
    read_blocked_for(paths)
}

/// Cleans stale `blocked.json` temporary files and reads persisted blocked-work state if present.
///
/// # Errors
/// Returns [`StoreError`] if cleanup, reading, or JSON deserialization fails.
pub fn load_blocked_file<T: DeserializeOwned>(paths: &StatePaths) -> Result<Option<T>, StoreError> {
    load_blocked_for(paths)
}

#[derive(Debug, Clone)]
pub struct StateStore {
    paths: StatePaths,
}

impl StateStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, mode: RunMode) -> Self {
        Self {
            paths: StatePaths::new(root, mode),
        }
    }

    /// Creates a [`StateStore`] rooted under the default machine-state directory.
    ///
    /// # Errors
    /// Returns [`StoreError::MissingHomeDirectory`] if the default root cannot be resolved.
    pub fn default_for_mode(mode: RunMode) -> Result<Self, StoreError> {
        Ok(Self::new(default_state_root()?, mode))
    }

    #[must_use]
    pub const fn paths(&self) -> &StatePaths {
        &self.paths
    }

    #[must_use]
    pub const fn mode(&self) -> RunMode {
        self.paths.mode()
    }

    /// Creates the state directory layout (`state_dir`) for this mode.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if any directory cannot be created.
    pub fn ensure_layout(&self) -> Result<(), StoreError> {
        ensure_layout_for(&self.paths)
    }

    /// Attempts to acquire the non-blocking exclusive run lock for this store's mode.
    ///
    /// Returns [`RunLockAcquisition::Busy`] immediately if another run currently holds the lock,
    /// without modifying the lock file or state.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if the state directory or lock file cannot be opened or locked.
    pub fn try_acquire_run_lock(&self) -> Result<RunLockAcquisition, StoreError> {
        create_dir_all_checked(self.paths.state_dir())?;
        let lock_path = self.paths.lock_file();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|source| io_err("open lock file", lock_path, source))?;

        match file.try_lock() {
            Ok(()) => {
                write_lock_metadata(&mut file, lock_path)?;
                atomic_fs::cleanup_temp_files_in_dir(self.paths.state_dir(), STATE_TEMP_PREFIX)?;
                atomic_fs::cleanup_temp_files_in_dir(self.paths.state_dir(), BLOCKED_TEMP_PREFIX)?;
                Ok(RunLockAcquisition::Acquired(RunLock {
                    file,
                    paths: self.paths.clone(),
                    released: false,
                }))
            }
            Err(TryLockError::WouldBlock) => Ok(RunLockAcquisition::Busy),
            Err(TryLockError::Error(source)) => Err(io_err("acquire lock", lock_path, source)),
        }
    }

    /// Reads and strictly validates the persisted machine state, returning `Ok(None)` if
    /// `state.json` does not exist yet.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the file cannot be read, contains invalid JSON, fails schema
    /// validation, or belongs to the opposite [`RunMode`].
    pub fn load_state(&self) -> Result<Option<MachineState>, StoreError> {
        load_state_for(&self.paths)
    }

    /// Reads persisted observations from `observations.json` if present.
    ///
    /// # Errors
    /// Returns [`StoreError`] if reading or JSON deserialization fails.
    pub fn load_observations<T: DeserializeOwned>(&self) -> Result<Option<T>, StoreError> {
        load_observations_for(&self.paths)
    }

    /// Reads persisted blocked-work state from `blocked.json` if present.
    ///
    /// # Errors
    /// Returns [`StoreError`] if reading or JSON deserialization fails.
    pub fn read_blocked_file<T: DeserializeOwned>(&self) -> Result<Option<T>, StoreError> {
        read_blocked_for(&self.paths)
    }
}

#[derive(Debug)]
pub enum RunLockAcquisition {
    Acquired(RunLock),
    Busy,
}

#[derive(Debug)]
pub struct RunLock {
    file: File,
    paths: StatePaths,
    released: bool,
}

impl RunLock {
    #[must_use]
    pub const fn paths(&self) -> &StatePaths {
        &self.paths
    }

    #[must_use]
    pub const fn mode(&self) -> RunMode {
        self.paths.mode()
    }

    /// Creates the state directory layout (`state_dir`) for this mode.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if any directory cannot be created.
    pub fn ensure_layout(&self) -> Result<(), StoreError> {
        ensure_layout_for(&self.paths)
    }

    /// Reads and validates the current persisted state while holding the run lock.
    ///
    /// # Errors
    /// Returns [`StoreError`] if reading, parsing, or mode validation fails.
    pub fn load_state(&self) -> Result<Option<MachineState>, StoreError> {
        load_state_for(&self.paths)
    }

    /// Stages a validated [`MachineState`] into a synced temporary file in the same directory as
    /// `state.json`, ready for atomic replacement via [`StagedStateWrite::commit`].
    ///
    /// # Errors
    /// Returns [`StoreError`] if `state.mode()` does not match this lock's mode or if writing or
    /// syncing the temporary file fails.
    pub fn stage_state(&self, state: &MachineState) -> Result<StagedStateWrite<'_>, StoreError> {
        if state.mode() != self.paths.mode() {
            return Err(StoreError::ModeMismatch {
                expected: self.paths.mode(),
                found: state.mode(),
            });
        }
        let mut payload =
            serde_json::to_vec_pretty(state).map_err(|source| StoreError::InvalidJson {
                path: self.paths.state_file().display().to_string(),
                source,
            })?;
        payload.push(b'\n');

        create_dir_all_checked(self.paths.state_dir())?;
        let temp_path =
            atomic_fs::write_synced_temp_file(self.paths.state_dir(), STATE_TEMP_PREFIX, &payload)?;
        Ok(StagedStateWrite {
            _lock: self,
            temp_path,
            target_path: self.paths.state_file().to_path_buf(),
            committed: false,
        })
    }

    /// Atomically persists `state` to `state.json` (or `dry-run/state.json` in dry-run mode).
    ///
    /// # Errors
    /// Returns [`StoreError`] if mode validation, staging, rename, or directory sync fails.
    pub fn save_state(&self, state: &MachineState) -> Result<(), StoreError> {
        self.stage_state(state)?.commit()
    }

    /// Atomically persists `observations.json` under the active run lock.
    ///
    /// # Errors
    /// Returns [`StoreError`] on serialization, staging, rename, or directory sync failure.
    pub fn save_observations(&self, value: &impl Serialize) -> Result<(), StoreError> {
        save_observations_for(&self.paths, value)
    }

    /// Atomically persists `blocked.json` under the active run lock.
    ///
    /// # Errors
    /// Returns [`StoreError`] on mode mismatch, serialization, staging, rename, or directory sync
    /// failure.
    pub fn save_blocked_file(
        &self,
        mode: RunMode,
        value: &impl Serialize,
    ) -> Result<(), StoreError> {
        if mode != self.paths.mode() {
            return Err(StoreError::ModeMismatch {
                expected: self.paths.mode(),
                found: mode,
            });
        }
        save_blocked_for(&self.paths, value)
    }

    /// Explicitly unlocks the run lock so callers can observe unlock errors.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if unlocking the OS file lock fails.
    pub fn release(mut self) -> Result<(), StoreError> {
        self.released = true;
        self.file
            .unlock()
            .map_err(|source| io_err("unlock lock file", self.paths.lock_file(), source))
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.file.unlock();
        }
    }
}

#[derive(Debug)]
pub struct StagedStateWrite<'a> {
    _lock: &'a RunLock,
    temp_path: PathBuf,
    target_path: PathBuf,
    committed: bool,
}

impl StagedStateWrite<'_> {
    #[must_use]
    pub fn temp_path(&self) -> &Path {
        &self.temp_path
    }

    /// Atomically replaces the target state file with the staged temporary file and syncs the
    /// parent directory.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if the rename or parent directory sync fails.
    pub fn commit(mut self) -> Result<(), StoreError> {
        self.committed = true;
        atomic_fs::rename_and_sync_dir(&self.temp_path, &self.target_path).map_err(Into::into)
    }

    /// Discards the staged temporary file without modifying the target state file.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if removing the temporary file fails.
    pub fn abort(mut self) -> Result<(), StoreError> {
        self.committed = true;
        atomic_fs::remove_file_if_present(&self.temp_path).map_err(Into::into)
    }
}

impl Drop for StagedStateWrite<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}
