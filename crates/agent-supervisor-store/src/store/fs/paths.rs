use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
};

use super::{RunMode, StoreError};
use crate::store::DecisionId;

const APP_DIR_NAME: &str = "agent-supervisor";
const DRY_RUN_DIR_NAME: &str = "dry-run";
const DATABASE_FILE_NAME: &str = "state.sqlite3";
const WAL_FILE_NAME: &str = "state.sqlite3-wal";
const SHM_FILE_NAME: &str = "state.sqlite3-shm";
const LEGACY_BACKUP_DIR_NAME: &str = "legacy-json-backups";
const STATE_FILE_NAME: &str = "state.json";
const BLOCKED_FILE_NAME: &str = "blocked.json";
const OBSERVATIONS_FILE_NAME: &str = "observations.json";
const LOCK_FILE_NAME: &str = "run.lock";
const PAUSED_FILE_NAME: &str = "paused";
const IGNORED_DIR_NAME: &str = "ignored";
const RELAUNCH_DIR_NAME: &str = "relaunch";
const REVIEW_CONTINUATIONS_DIR_NAME: &str = "review-continue";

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
    database_file: PathBuf,
    state_file: PathBuf,
    lock_file: PathBuf,
}

impl StatePaths {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, mode: RunMode) -> Self {
        let root = root.into();
        let state_dir = match mode {
            RunMode::Live => root.clone(),
            RunMode::DryRun => root.join(DRY_RUN_DIR_NAME),
        };
        let database_file = state_dir.join(DATABASE_FILE_NAME);
        let state_file = state_dir.join(STATE_FILE_NAME);
        let lock_file = state_dir.join(LOCK_FILE_NAME);
        Self {
            root,
            mode,
            state_dir,
            database_file,
            state_file,
            lock_file,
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
    pub fn database_file(&self) -> &Path {
        &self.database_file
    }

    #[must_use]
    pub fn wal_file(&self) -> PathBuf {
        self.state_dir.join(WAL_FILE_NAME)
    }

    #[must_use]
    pub fn shm_file(&self) -> PathBuf {
        self.state_dir.join(SHM_FILE_NAME)
    }

    #[must_use]
    pub(crate) fn legacy_backup_root(&self) -> PathBuf {
        self.state_dir.join(LEGACY_BACKUP_DIR_NAME)
    }

    #[must_use]
    pub fn state_file(&self) -> &Path {
        &self.state_file
    }

    #[must_use]
    pub fn blocked_file(&self) -> PathBuf {
        self.state_dir.join(BLOCKED_FILE_NAME)
    }

    #[must_use]
    pub fn observations_file(&self) -> PathBuf {
        self.state_dir.join(OBSERVATIONS_FILE_NAME)
    }

    #[must_use]
    pub fn lock_file(&self) -> &Path {
        &self.lock_file
    }

    #[must_use]
    pub fn paused_file(&self) -> PathBuf {
        self.state_dir.join(PAUSED_FILE_NAME)
    }

    #[must_use]
    pub fn ignored_dir(&self) -> PathBuf {
        self.state_dir.join(IGNORED_DIR_NAME)
    }

    #[must_use]
    pub(crate) fn relaunch_dir(&self) -> PathBuf {
        self.state_dir.join(RELAUNCH_DIR_NAME)
    }

    #[must_use]
    pub(crate) fn review_continuations_dir(&self) -> PathBuf {
        self.state_dir.join(REVIEW_CONTINUATIONS_DIR_NAME)
    }

    #[must_use]
    pub fn ignored_path(&self, id: &DecisionId) -> PathBuf {
        self.ignored_dir().join(id.as_str())
    }

    #[must_use]
    pub fn relaunch_path(&self, id: &DecisionId) -> PathBuf {
        self.relaunch_dir().join(id.as_str())
    }

    #[must_use]
    pub fn review_continuation_path(&self, id: &DecisionId) -> PathBuf {
        self.review_continuations_dir().join(id.as_str())
    }
}
