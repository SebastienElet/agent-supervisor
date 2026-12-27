use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use crate::command::{CommandOptions, ProcessError, StreamPolicy, execute_command_raw};

use super::{
    ActiveWorktree, AgentSnapshot, HerdrError, HerdrSnapshot, MAX_SNAPSHOT_BYTES,
    parse::{parse_snapshot_with_limit, try_parse_api_error},
    sessions::{
        DEFAULT_GIT_COMMAND_TIMEOUT as SESSIONS_GIT_COMMAND_TIMEOUT,
        DEFAULT_GIT_DEADLINE as SESSIONS_GIT_DEADLINE, GitReadOptions,
    },
};

pub const READ_ONLY_ARGS: [&str; 2] = ["api", "snapshot"];
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_GIT_COMMAND_TIMEOUT: Duration = SESSIONS_GIT_COMMAND_TIMEOUT;
pub const DEFAULT_GIT_DEADLINE: Duration = SESSIONS_GIT_DEADLINE;

const MAX_STDERR_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Debug, Clone)]
pub struct HerdrSnapshotReader {
    program: PathBuf,
    timeout: Duration,
    max_output_bytes: usize,
    git_program: PathBuf,
    git_command_timeout: Duration,
    git_deadline: Duration,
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
            git_program: PathBuf::from("git"),
            git_command_timeout: DEFAULT_GIT_COMMAND_TIMEOUT,
            git_deadline: DEFAULT_GIT_DEADLINE,
        }
    }

    #[must_use]
    pub fn with_git_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.git_program = program.into();
        self
    }

    /// Overrides the per-command timeout for local Git metadata enrichment.
    ///
    /// # Errors
    /// Returns [`HerdrError::InvalidConfig`] if `timeout` is zero.
    pub fn with_git_command_timeout(mut self, timeout: Duration) -> Result<Self, HerdrError> {
        if timeout.is_zero() {
            return Err(HerdrError::InvalidConfig {
                field: "git_command_timeout",
                reason: "must be > 0",
            });
        }
        self.git_command_timeout = timeout;
        Ok(self)
    }

    /// Overrides the overall deadline for local Git metadata enrichment.
    ///
    /// # Errors
    /// Returns [`HerdrError::InvalidConfig`] if `deadline` is zero.
    pub fn with_git_deadline(mut self, deadline: Duration) -> Result<Self, HerdrError> {
        if deadline.is_zero() {
            return Err(HerdrError::InvalidConfig {
                field: "git_deadline",
                reason: "must be > 0",
            });
        }
        self.git_deadline = deadline;
        Ok(self)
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

    #[must_use]
    pub fn git_program(&self) -> &Path {
        &self.git_program
    }

    #[must_use]
    pub const fn git_command_timeout(&self) -> Duration {
        self.git_command_timeout
    }

    #[must_use]
    pub const fn git_deadline(&self) -> Duration {
        self.git_deadline
    }

    #[must_use]
    pub fn read_recent_agent_output(&self, agent: &AgentSnapshot) -> Option<String> {
        let mut command = Command::new(&self.program);
        command.args([
            "pane",
            "read",
            "--source",
            "recent-unwrapped",
            "--lines",
            "120",
            "--format",
            "text",
            "--",
            agent.pane_id().as_str(),
        ]);
        let options = CommandOptions::new(self.timeout.min(Duration::from_secs(2)))
            .with_stdout(StreamPolicy::Reject {
                max_bytes: 64 * 1024,
            })
            .with_stderr(StreamPolicy::Discard);
        let output = execute_command_raw(&mut command, None, options).ok()?;
        if output.exit_code != Some(0) {
            return None;
        }
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        let result = response.get("result")?;
        let read = result.get("read")?;
        if result.get("type")?.as_str()? != "pane_read"
            || read.get("pane_id")?.as_str()? != agent.pane_id().as_str()
            || read.get("workspace_id")?.as_str()? != agent.workspace_id().as_str()
            || read.get("tab_id")?.as_str()? != agent.tab_id().as_str()
            || read.get("format")?.as_str()? != "text"
            || read.get("source")?.as_str()? != "recent_unwrapped"
        {
            return None;
        }
        read.get("text")?.as_str().map(str::to_owned)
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
        let enrichment = super::sessions::read(
            &output.stdout,
            &GitReadOptions {
                program: &self.git_program,
                command_timeout: self.git_command_timeout,
                overall_deadline: self.git_deadline,
            },
        )?;
        snapshot.apply_session_enrichment(
            enrichment.identities,
            enrichment.unresolved_workspaces,
            enrichment.partial_errors,
        );
        Ok((snapshot, enrichment.active_worktrees))
    }
}

impl Default for HerdrSnapshotReader {
    fn default() -> Self {
        Self::new()
    }
}
