use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use crate::command::{CommandOptions, ProcessError, StreamPolicy, execute_command_raw};

use super::{
    ActiveWorktree, HerdrError, HerdrSnapshot, MAX_SNAPSHOT_BYTES,
    parse::{parse_snapshot_with_limit, try_parse_api_error},
};

pub const READ_ONLY_ARGS: [&str; 2] = ["api", "snapshot"];
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_STDERR_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Debug, Clone)]
pub struct HerdrSnapshotReader {
    program: PathBuf,
    timeout: Duration,
    max_output_bytes: usize,
}

impl HerdrSnapshotReader {
    #[must_use]
    pub fn new() -> Self {
        Self::with_program("herdr")
    }

    #[must_use]
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: MAX_SNAPSHOT_BYTES,
        }
    }

    /// Overrides the subprocess timeout.
    ///
    /// # Errors
    /// Returns [`HerdrError::InvalidConfig`] if `timeout` is zero.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, HerdrError> {
        if timeout.is_zero() {
            return Err(HerdrError::InvalidConfig {
                field: "timeout",
                reason: "must be > 0",
            });
        }
        self.timeout = timeout;
        Ok(self)
    }

    /// Overrides the maximum accepted stdout size in bytes.
    ///
    /// # Errors
    /// Returns [`HerdrError::InvalidConfig`] if `max_output_bytes` is zero.
    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Result<Self, HerdrError> {
        if max_output_bytes == 0 {
            return Err(HerdrError::InvalidConfig {
                field: "max_output_bytes",
                reason: "must be >= 1",
            });
        }
        self.max_output_bytes = max_output_bytes;
        Ok(self)
    }

    #[must_use]
    pub fn program(&self) -> &Path {
        &self.program
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    #[must_use]
    pub const fn max_output_bytes(&self) -> usize {
        self.max_output_bytes
    }

    /// Runs `<program> api snapshot` in read-only mode and returns the validated snapshot.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if execution, timeout/size limits, or snapshot validation fails.
    pub fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.read_snapshot_with_worktrees()
            .map(|(snapshot, _)| snapshot)
    }

    /// Runs `<program> api snapshot` in read-only mode and returns both the validated normalized
    /// snapshot and active workspace checkout descriptors kept out of serialized snapshots.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if execution, timeout/size limits, or snapshot validation fails.
    pub fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        let mut command = Command::new(&self.program);
        command.args(READ_ONLY_ARGS);
        let options = CommandOptions::new(self.timeout)
            .with_stdout(StreamPolicy::Reject {
                max_bytes: self.max_output_bytes,
            })
            .with_stderr(StreamPolicy::Truncate {
                max_bytes: MAX_STDERR_BYTES,
            })
            .with_poll_interval(POLL_INTERVAL);

        let output = execute_command_raw(&mut command, None, options).map_err(|err| match err {
            ProcessError::SpawnFailed(source) => HerdrError::SpawnFailed {
                program: self.program.clone(),
                source,
            },
            ProcessError::TimedOut { .. } => HerdrError::TimedOut {
                timeout: self.timeout,
            },
            ProcessError::OutputTooLarge { limit_bytes } => {
                HerdrError::OutputTooLarge { limit: limit_bytes }
            }
            ProcessError::StdinWrite(source) | ProcessError::Io(source) => HerdrError::Io(source),
        })?;

        if output.exit_code != Some(0) {
            if let Some(api_err) = try_parse_api_error(&output.stdout) {
                return Err(api_err);
            }
            let stderr_text = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(HerdrError::CommandFailed {
                status_code: output.exit_code,
                stderr: stderr_text,
            });
        }

        let mut snapshot = parse_snapshot_with_limit(&output.stdout, self.max_output_bytes)?;
        let (identities, active_worktrees) = super::sessions::read(&output.stdout)?;
        snapshot.set_active_issue_sessions(identities);
        Ok((snapshot, active_worktrees))
    }
}

impl Default for HerdrSnapshotReader {
    fn default() -> Self {
        Self::new()
    }
}
