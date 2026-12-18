use std::{
    env,
    ffi::OsStr,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use super::{DecisionId, HandledRecord, MachineState, RunMode, StoreError};

const APP_DIR_NAME: &str = "agent-supervisor";
const DRY_RUN_DIR_NAME: &str = "dry-run";
const STATE_FILE_NAME: &str = "state.json";
const LOCK_FILE_NAME: &str = "run.lock";
const CLAIMS_DIR_NAME: &str = "claims";
const HANDLED_DIR_NAME: &str = "handled";
const STATE_TEMP_PREFIX: &str = ".state.json.tmp.";
const HANDLED_TEMP_PREFIX: &str = ".handled.tmp.";
const MAX_TEMP_FILE_ATTEMPTS: usize = 64;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolves the default machine-state root directory (`$XDG_STATE_HOME/agent-supervisor` when
/// `XDG_STATE_HOME` is an absolute path, otherwise `$HOME/.local/state/agent-supervisor`).
///
/// # Errors
/// Returns [`StoreError::MissingHomeDirectory`] if neither a valid absolute `XDG_STATE_HOME` nor
/// an absolute `HOME` environment variable is set.
pub fn default_state_root() -> Result<PathBuf, StoreError> {
    let xdg_state_home = env::var_os("XDG_STATE_HOME");
    let home = env::var_os("HOME");
    resolve_state_root(xdg_state_home.as_deref(), home.as_deref())
}

/// Pure resolver for the default machine-state root directory from explicit environment values.
///
/// # Errors
/// Returns [`StoreError::MissingHomeDirectory`] if neither an absolute `xdg_state_home` nor an
/// absolute `home` path is supplied.
pub fn resolve_state_root(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, StoreError> {
    if let Some(raw_xdg) = xdg_state_home
        && !raw_xdg.is_empty()
    {
        let xdg_path = Path::new(raw_xdg);
        if xdg_path.is_absolute() {
            return Ok(xdg_path.join(APP_DIR_NAME));
        }
    }

    if let Some(raw_home) = home
        && !raw_home.is_empty()
    {
        let home_path = Path::new(raw_home);
        if home_path.is_absolute() {
            return Ok(home_path.join(".local").join("state").join(APP_DIR_NAME));
        }
    }

    Err(StoreError::MissingHomeDirectory)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatePaths {
    root: PathBuf,
    mode: RunMode,
    state_dir: PathBuf,
    state_file: PathBuf,
    lock_file: PathBuf,
    claims_dir: PathBuf,
    handled_dir: PathBuf,
}

impl StatePaths {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, mode: RunMode) -> Self {
        let root = root.into();
        let state_dir = match mode {
            RunMode::Live => root.clone(),
            RunMode::DryRun => root.join(DRY_RUN_DIR_NAME),
        };
        let state_file = state_dir.join(STATE_FILE_NAME);
        let lock_file = state_dir.join(LOCK_FILE_NAME);
        let claims_dir = state_dir.join(CLAIMS_DIR_NAME);
        let handled_dir = state_dir.join(HANDLED_DIR_NAME);
        Self {
            root,
            mode,
            state_dir,
            state_file,
            lock_file,
            claims_dir,
            handled_dir,
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub const fn mode(&self) -> RunMode {
        self.mode
    }

    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    #[must_use]
    pub fn state_file(&self) -> &Path {
        &self.state_file
    }

    #[must_use]
    pub fn lock_file(&self) -> &Path {
        &self.lock_file
    }

    #[must_use]
    pub fn claims_dir(&self) -> &Path {
        &self.claims_dir
    }

    #[must_use]
    pub fn handled_dir(&self) -> &Path {
        &self.handled_dir
    }

    #[must_use]
    pub fn claim_path(&self, id: &DecisionId) -> PathBuf {
        self.claims_dir.join(id.as_str())
    }

    #[must_use]
    pub fn handled_path(&self, id: &DecisionId) -> PathBuf {
        self.handled_dir.join(id.as_str())
    }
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

    /// Creates the state directory layout (`state_dir`, `claims/`, `handled/`) for this mode.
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
                cleanup_temp_files_in_dir(self.paths.state_dir(), STATE_TEMP_PREFIX)?;
                cleanup_temp_files_in_dir(self.paths.handled_dir(), HANDLED_TEMP_PREFIX)?;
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

    /// Reads a persisted `handled/<decision-id>` record if present.
    ///
    /// # Errors
    /// Returns [`StoreError`] if reading or JSON parsing fails, or if the record's `decision_id`
    /// does not match `id`.
    pub fn read_handled_record(
        &self,
        id: &DecisionId,
    ) -> Result<Option<HandledRecord>, StoreError> {
        read_handled_record_for(&self.paths, id)
    }

    /// Lists all decision IDs recorded under `handled/`, sorted lexicographically.
    ///
    /// # Errors
    /// Returns [`StoreError`] if reading `handled/` fails or an unexpected invalid entry exists.
    pub fn list_handled_ids(&self) -> Result<Vec<DecisionId>, StoreError> {
        let dir = self.paths.handled_dir();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(io_err("read handled directory", dir, source)),
        };

        let mut ids = Vec::new();
        for entry_res in entries {
            let entry = entry_res.map_err(|source| io_err("read handled entry", dir, source))?;
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                return Err(StoreError::InvalidField {
                    field: "handled_entry",
                    reason: "non-UTF-8 filename in handled directory",
                });
            };
            if name_str.starts_with('.') {
                continue;
            }
            ids.push(DecisionId::parse(name_str)?);
        }
        ids.sort();
        Ok(ids)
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

    /// Creates the state directory layout (`state_dir`, `claims/`, `handled/`) for this mode.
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
            write_synced_temp_file(self.paths.state_dir(), STATE_TEMP_PREFIX, &payload)?;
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

    pub(crate) fn save_observations(
        &self,
        value: &impl serde::Serialize,
    ) -> Result<(), StoreError> {
        let target = self.paths.state_dir().join("observations.json");
        let payload =
            serde_json::to_vec_pretty(value).map_err(|source| StoreError::InvalidJson {
                path: target.display().to_string(),
                source,
            })?;
        let temporary =
            write_synced_temp_file(self.paths.state_dir(), STATE_TEMP_PREFIX, &payload)?;
        rename_and_sync_dir(&temporary, &target)
    }

    /// Atomically persists a `handled/<decision-id>` record.
    ///
    /// Replaying an identical record is idempotent; attempting to overwrite an existing record with
    /// different content returns [`StoreError::HandledRecordConflict`].
    ///
    /// # Errors
    /// Returns [`StoreError`] if an incompatible record already exists or atomic persistence fails.
    pub fn write_handled_record(&self, record: &HandledRecord) -> Result<PathBuf, StoreError> {
        let target_path = self.paths.handled_path(record.decision_id());
        if let Some(existing) = read_handled_record_for(&self.paths, record.decision_id())? {
            if existing == *record {
                return Ok(target_path);
            }
            return Err(StoreError::HandledRecordConflict {
                id: record.decision_id().to_string(),
            });
        }

        let mut payload =
            serde_json::to_vec_pretty(record).map_err(|source| StoreError::InvalidJson {
                path: target_path.display().to_string(),
                source,
            })?;
        payload.push(b'\n');

        create_dir_all_checked(self.paths.handled_dir())?;
        let temp_path =
            write_synced_temp_file(self.paths.handled_dir(), HANDLED_TEMP_PREFIX, &payload)?;
        rename_and_sync_dir(&temp_path, &target_path)?;
        Ok(target_path)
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
        rename_and_sync_dir(&self.temp_path, &self.target_path)
    }

    /// Discards the staged temporary file without modifying the target state file.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if removing the temporary file fails.
    pub fn abort(mut self) -> Result<(), StoreError> {
        self.committed = true;
        match fs::remove_file(&self.temp_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(io_err("remove staged temp file", &self.temp_path, source)),
        }
    }
}

impl Drop for StagedStateWrite<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

fn io_err(operation: &'static str, path: &Path, source: io::Error) -> StoreError {
    StoreError::Io {
        operation,
        path: path.display().to_string(),
        source,
    }
}

fn create_dir_all_checked(path: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(path).map_err(|source| io_err("create directory", path, source))
}

fn ensure_layout_for(paths: &StatePaths) -> Result<(), StoreError> {
    create_dir_all_checked(paths.state_dir())?;
    create_dir_all_checked(paths.claims_dir())?;
    create_dir_all_checked(paths.handled_dir())?;
    Ok(())
}

fn write_lock_metadata(file: &mut File, lock_path: &Path) -> Result<(), StoreError> {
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

fn load_state_for(paths: &StatePaths) -> Result<Option<MachineState>, StoreError> {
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

fn read_handled_record_for(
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

fn create_unique_temp_file(dir: &Path, prefix: &str) -> Result<(PathBuf, File), StoreError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{prefix}{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(io_err("create temp file", &candidate, source)),
        }
    }
    Err(io_err(
        "allocate unique temp file",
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
        return Err(io_err("write temp file", &temp_path, source));
    }
    if let Err(source) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(io_err("sync temp file", &temp_path, source));
    }
    drop(file);
    Ok(temp_path)
}

fn rename_and_sync_dir(temp_path: &Path, target_path: &Path) -> Result<(), StoreError> {
    if let Err(source) = fs::rename(temp_path, target_path) {
        let _ = fs::remove_file(temp_path);
        return Err(io_err("rename temp file into place", target_path, source));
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
        Err(source) => return Err(io_err("scan directory for stale temp files", dir, source)),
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
            Err(source) => return Err(io_err("remove stale temp file", &path, source)),
        }
    }
    Ok(())
}
