mod paths;
mod persistence;

pub use paths::{StatePaths, default_state_root, resolve_state_root};
use persistence::{
    create_dir_all_checked, ensure_layout_for, io_err, load_observations_for, load_state_for,
    read_blocked_for, write_lock_metadata,
};

use std::{
    fs::{File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
};

use agent_supervisor_domain::Timestamp;
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    atomic_fs,
    journal::PassJournalEntry,
    retention::{StoreCompactionStats, StoreRetentionPolicy},
};

use super::{
    MachineState, RunMode, StoreError,
    sqlite::{
        self, JsonImportReport, JsonRollbackReport, PassCommit, SQLITE_IMPORT_TEMP_PREFIX,
        SqlitePragmas, StagedSqliteCommit,
    },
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
                atomic_fs::cleanup_temp_files_in_dir(self.paths.state_dir(), STATE_TEMP_PREFIX)?;
                atomic_fs::cleanup_temp_files_in_dir(self.paths.state_dir(), BLOCKED_TEMP_PREFIX)?;
                atomic_fs::cleanup_temp_files_in_dir(
                    self.paths.state_dir(),
                    SQLITE_IMPORT_TEMP_PREFIX,
                )?;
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

    /// Runs verified one-time import from legacy JSON files (`state.json`, `blocked.json`,
    /// `observations.json`) into the SQLite WAL store with an intact SHA-256 backup.
    ///
    /// # Errors
    /// Fails closed without creating the database if any legacy file is corrupt or mismatches the
    /// store mode, or if backup/post-import verification fails.
    pub fn import_legacy_json(&self) -> Result<Option<JsonImportReport>, StoreError> {
        sqlite::import_legacy_json(&self.paths)
    }

    /// Restores legacy JSON files from a verified backup directory and removes the SQLite store.
    ///
    /// # Errors
    /// Fails closed without modifying the SQLite database if the backup manifest or checksums fail
    /// verification.
    pub fn rollback_json_import(
        &self,
        backup_dir: &Path,
    ) -> Result<JsonRollbackReport, StoreError> {
        sqlite::rollback_json_import(&self.paths, backup_dir)
    }

    /// Reads and validates the current persisted state while holding the run lock, importing any
    /// legacy JSON state into SQLite WAL first.
    ///
    /// # Errors
    /// Returns [`StoreError`] if migration, reading, parsing, or mode validation fails.
    pub fn load_state(&self) -> Result<Option<MachineState>, StoreError> {
        let _ = self.import_legacy_json()?;
        sqlite::load_state_sqlite(self.paths.database_file(), self.paths.mode())
    }

    /// Stages a validated [`MachineState`] inside an uncommitted SQLite `BEGIN IMMEDIATE`
    /// transaction, ready for atomic commit via [`StagedStateWrite::commit`].
    ///
    /// # Errors
    /// Returns [`StoreError`] if `state.mode()` mismatches this lock's mode or SQLite staging
    /// fails.
    pub fn stage_state(&self, state: &MachineState) -> Result<StagedStateWrite<'_>, StoreError> {
        if state.mode() != self.paths.mode() {
            return Err(StoreError::ModeMismatch {
                expected: self.paths.mode(),
                found: state.mode(),
            });
        }
        let _ = self.import_legacy_json()?;
        let inner =
            sqlite::stage_state_commit(self.paths.database_file(), self.paths.mode(), state)?;
        Ok(StagedStateWrite { _lock: self, inner })
    }

    /// Atomically persists `state` (including lifecycles, intention outbox, and decision history)
    /// into the SQLite WAL database in a single transaction.
    ///
    /// # Errors
    /// Returns [`StoreError`] if mode validation, migration, staging, or SQLite commit fails.
    pub fn save_state(&self, state: &MachineState) -> Result<(), StoreError> {
        self.stage_state(state)?.commit()
    }

    /// Stages a multi-entity pass commit (`MachineState`, blocked tracker, observations, pass
    /// journal, and bounded compaction) inside one SQLite `BEGIN IMMEDIATE` transaction.
    ///
    /// # Errors
    /// Returns [`StoreError`] if validation, migration, or SQLite staging fails.
    pub fn stage_pass(&self, commit: PassCommit<'_>) -> Result<StagedPassCommit<'_>, StoreError> {
        let _ = self.import_legacy_json()?;
        let inner =
            sqlite::stage_pass_commit(self.paths.database_file(), self.paths.mode(), commit)?;
        Ok(StagedPassCommit { _lock: self, inner })
    }

    /// Commits a multi-entity supervisor pass (`MachineState`, lifecycle outbox, blocked tracker,
    /// observations, pass journal, and bounded retention) atomically in one SQLite transaction.
    ///
    /// # Errors
    /// Returns [`StoreError`] if validation, migration, or SQLite commit fails.
    pub fn commit_pass(&self, commit: PassCommit<'_>) -> Result<StoreCompactionStats, StoreError> {
        self.stage_pass(commit)?.commit()
    }

    /// Applies bounded retention compaction across persisted `MachineState` and `pass_journal` in
    /// one SQLite transaction.
    ///
    /// # Errors
    /// Returns [`StoreError`] if migration, reading, or SQLite commit fails.
    pub fn compact_store(
        &self,
        now: &Timestamp,
        policy: &StoreRetentionPolicy,
    ) -> Result<StoreCompactionStats, StoreError> {
        let _ = self.import_legacy_json()?;
        sqlite::compact_sqlite_store(self.paths.database_file(), self.paths.mode(), now, policy)
    }

    /// Atomically persists observations inside the SQLite WAL store under the active run lock.
    ///
    /// # Errors
    /// Returns [`StoreError`] on migration, serialization, or SQLite commit failure.
    pub fn save_observations(&self, value: &impl Serialize) -> Result<(), StoreError> {
        let _ = self.import_legacy_json()?;
        sqlite::save_observations_sqlite(self.paths.database_file(), self.paths.mode(), value)
    }

    /// Atomically persists blocked-tracker state inside the SQLite WAL store under the active run
    /// lock.
    ///
    /// # Errors
    /// Returns [`StoreError`] on mode mismatch, migration, serialization, or SQLite commit failure.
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
        let _ = self.import_legacy_json()?;
        sqlite::save_blocked_sqlite(self.paths.database_file(), self.paths.mode(), mode, value)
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
    inner: StagedSqliteCommit,
}

impl StagedStateWrite<'_> {
    #[must_use]
    pub fn database_path(&self) -> &Path {
        self.inner.database_path()
    }

    /// Commits the staged state transaction durably into the SQLite WAL database.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] if committing the SQLite transaction fails.
    pub fn commit(self) -> Result<(), StoreError> {
        let _ = self.inner.commit()?;
        Ok(())
    }

    /// Rolls back the staged state transaction without modifying committed state.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] if rolling back the SQLite transaction fails.
    pub fn abort(self) -> Result<(), StoreError> {
        self.inner.abort()
    }
}

#[derive(Debug)]
pub struct StagedPassCommit<'a> {
    _lock: &'a RunLock,
    inner: StagedSqliteCommit,
}

impl StagedPassCommit<'_> {
    #[must_use]
    pub fn database_path(&self) -> &Path {
        self.inner.database_path()
    }

    #[must_use]
    pub const fn stats(&self) -> StoreCompactionStats {
        self.inner.stats()
    }

    /// Commits all staged pass entities atomically in one SQLite transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] if committing the SQLite transaction fails.
    pub fn commit(self) -> Result<StoreCompactionStats, StoreError> {
        self.inner.commit()
    }

    /// Rolls back all staged pass entities atomically.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] if rolling back the SQLite transaction fails.
    pub fn abort(self) -> Result<(), StoreError> {
        self.inner.abort()
    }
}
