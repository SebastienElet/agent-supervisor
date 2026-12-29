mod lock;
mod paths;
mod persistence;

pub use lock::{RunLock, RunLockAcquisition, StagedPassCommit, StagedStateWrite};
pub use paths::{StatePaths, default_state_root, resolve_state_root};
use persistence::{
    create_dir_all_checked, ensure_layout_for, io_err, load_observations_for, load_state_for,
    read_blocked_for, write_lock_metadata,
};

use std::{
    fs::{OpenOptions, TryLockError},
    path::PathBuf,
};

use serde::de::DeserializeOwned;

use crate::{atomic_fs, journal::PassJournalEntry};

use super::{
    MachineState, RunMode, StoreError,
    sqlite::{self, SQLITE_IMPORT_TEMP_PREFIX, SqlitePragmas},
};

const STATE_TEMP_PREFIX: &str = ".state.json.tmp.";
const BLOCKED_TEMP_PREFIX: &str = ".blocked.json.tmp.";

/// Reads persisted observations without acquiring a lock (from SQLite WAL when present, falling
/// back read-only to legacy `observations.json`).
///
/// # Errors
/// Returns [`StoreError`] if reading or deserialization fails.
pub fn load_observations<T: DeserializeOwned>(paths: &StatePaths) -> Result<Option<T>, StoreError> {
    if sqlite::database_exists(paths.database_file())? {
        return sqlite::load_observations_sqlite(paths.database_file());
    }
    load_observations_for(paths)
}

/// Reads persisted blocked-work state without cleaning stale temp files (from SQLite WAL when
/// present, falling back read-only to legacy `blocked.json`).
///
/// # Errors
/// Returns [`StoreError`] if reading, mode validation, or deserialization fails.
pub fn read_blocked_file<T: DeserializeOwned>(paths: &StatePaths) -> Result<Option<T>, StoreError> {
    if sqlite::database_exists(paths.database_file())? {
        return sqlite::load_blocked_sqlite(paths.database_file(), paths.mode());
    }
    read_blocked_for(paths)
}

/// Cleans stale `blocked.json` temporary files and reads persisted blocked-work state if present.
///
/// # Errors
/// Returns [`StoreError`] if cleanup, reading, mode validation, or deserialization fails.
pub fn load_blocked_file<T: DeserializeOwned>(paths: &StatePaths) -> Result<Option<T>, StoreError> {
    atomic_fs::cleanup_temp_files_in_dir(paths.state_dir(), BLOCKED_TEMP_PREFIX)?;
    read_blocked_file(paths)
}

/// Reads replayable pass journal entries in chronological order without acquiring a lock.
///
/// # Errors
/// Returns [`StoreError`] if reading or decoding pass journal rows fails.
pub fn load_pass_journal(
    paths: &StatePaths,
    limit: Option<usize>,
) -> Result<Vec<PassJournalEntry>, StoreError> {
    sqlite::load_pass_journal_sqlite(paths.database_file(), limit)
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
                for prefix in [
                    STATE_TEMP_PREFIX,
                    BLOCKED_TEMP_PREFIX,
                    SQLITE_IMPORT_TEMP_PREFIX,
                ] {
                    atomic_fs::cleanup_temp_files_in_dir(self.paths.state_dir(), prefix)?;
                }
                Ok(RunLockAcquisition::Acquired(RunLock::new(
                    file,
                    self.paths.clone(),
                )))
            }
            Err(TryLockError::WouldBlock) => Ok(RunLockAcquisition::Busy),
            Err(TryLockError::Error(source)) => Err(io_err("acquire lock", lock_path, source)),
        }
    }

    /// Reads and strictly validates the persisted machine state, returning `Ok(None)` if neither
    /// the SQLite WAL database nor a legacy `state.json` exists yet.
    ///
    /// # Errors
    /// Returns [`StoreError`] if reading, SQLite decoding, JSON parsing, schema validation, or
    /// mode verification fails.
    pub fn load_state(&self) -> Result<Option<MachineState>, StoreError> {
        if sqlite::database_exists(self.paths.database_file())? {
            return sqlite::load_state_sqlite(self.paths.database_file(), self.paths.mode());
        }
        load_state_for(&self.paths)
    }

    /// Reads persisted observations if present.
    ///
    /// # Errors
    /// Returns [`StoreError`] if reading or deserialization fails.
    pub fn load_observations<T: DeserializeOwned>(&self) -> Result<Option<T>, StoreError> {
        load_observations(&self.paths)
    }

    /// Reads persisted blocked-work state if present.
    ///
    /// # Errors
    /// Returns [`StoreError`] if reading, mode validation, or deserialization fails.
    pub fn read_blocked_file<T: DeserializeOwned>(&self) -> Result<Option<T>, StoreError> {
        read_blocked_file(&self.paths)
    }

    /// Reads replayable pass journal entries in chronological order.
    ///
    /// # Errors
    /// Returns [`StoreError`] if reading or decoding pass journal rows fails.
    pub fn load_pass_journal(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PassJournalEntry>, StoreError> {
        load_pass_journal(&self.paths, limit)
    }

    /// Inspects active SQLite durability pragmas if the SQLite store has been initialized.
    ///
    /// # Errors
    /// Returns [`StoreError`] if opening or querying the SQLite store fails.
    pub fn inspect_sqlite_pragmas(&self) -> Result<Option<SqlitePragmas>, StoreError> {
        sqlite::inspect_pragmas(self.paths.database_file())
    }
}
