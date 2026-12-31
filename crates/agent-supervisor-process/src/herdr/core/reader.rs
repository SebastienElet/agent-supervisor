use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_domain::HerdrRuntime;

use crate::command::{CommandOptions, StreamPolicy, execute_command_raw};

use super::{
    super::{
        ActiveWorktree, AgentSnapshot, HerdrError, HerdrSnapshot, HerdrSnapshotReader, HerdrSource,
        MAX_SNAPSHOT_BYTES,
        sessions::{DEFAULT_GIT_COMMAND_TIMEOUT, DEFAULT_GIT_DEADLINE, GitReadOptions},
    },
    model::AppWorld,
    rpc::list_terminals_via_connect,
    snapshot::build_herdr_snapshot,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const APP_LS_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Debug, Clone)]
pub struct HerdrCoreSnapshotReader {
    hc_program: PathBuf,
    app_program: PathBuf,
    timeout: Duration,
    max_output_bytes: usize,
    git_program: PathBuf,
    git_command_timeout: Duration,
    git_deadline: Duration,
}

impl HerdrCoreSnapshotReader {
    #[must_use]
    pub fn new() -> Self {
        Self::with_programs("hc", "herdr-app")
    }

    #[must_use]
    pub fn with_programs(hc_program: impl Into<PathBuf>, app_program: impl Into<PathBuf>) -> Self {
        Self {
            hc_program: hc_program.into(),
            app_program: app_program.into(),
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

    #[must_use]
    pub fn hc_program(&self) -> &Path {
        &self.hc_program
    }

    #[must_use]
    pub fn app_program(&self) -> &Path {
        &self.app_program
    }

    #[must_use]
    pub fn read_recent_agent_output(&self, agent: &AgentSnapshot) -> Option<String> {
        let addr = agent.terminal_id().core_terminal_address()?;
        let mut command = Command::new(&self.hc_program);
        command.args(["read", "--lines", "500", addr]);
        let options = CommandOptions::new(self.timeout.min(Duration::from_secs(2)))
            .with_stdout(StreamPolicy::Reject {
                max_bytes: 64 * 1024,
            })
            .with_stderr(StreamPolicy::Discard);
        let output = execute_command_raw(&mut command, None, options).ok()?;
        if output.exit_code != Some(0) {
            return None;
        }
        String::from_utf8(output.stdout).ok()
    }

    /// Queries `hc connect` (`terminal.list`) and best-effort `herdr-app ls` in read-only mode.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if `hc connect` fails, times out, or returns invalid JSON.
    pub fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        let list =
            list_terminals_via_connect(&self.hc_program, self.timeout, self.max_output_bytes)?;
        let world = self.read_app_world_best_effort();

        build_herdr_snapshot(
            &list,
            world.as_ref(),
            "herdr-core",
            &GitReadOptions {
                program: &self.git_program,
                command_timeout: self.git_command_timeout,
                overall_deadline: self.git_deadline,
            },
        )
    }

    fn read_app_world_best_effort(&self) -> Option<AppWorld> {
        let mut command = Command::new(&self.app_program);
        command.arg("ls");
        let options = CommandOptions::new(self.timeout.min(APP_LS_TIMEOUT))
            .with_stdout(StreamPolicy::Reject {
                max_bytes: self.max_output_bytes,
            })
            .with_stderr(StreamPolicy::Discard)
            .with_poll_interval(POLL_INTERVAL);
        let output = execute_command_raw(&mut command, None, options).ok()?;
        if output.exit_code != Some(0) {
            return None;
        }
        serde_json::from_slice::<AppWorld>(&output.stdout).ok()
    }
}

impl Default for HerdrCoreSnapshotReader {
    fn default() -> Self {
        Self::new()
    }
}

impl HerdrSource for HerdrCoreSnapshotReader {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.read_snapshot_with_worktrees()
            .map(|(snapshot, _)| snapshot)
    }

    fn read_recent_agent_output(&self, agent: &AgentSnapshot) -> Option<String> {
        Self::read_recent_agent_output(self, agent)
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Self::read_snapshot_with_worktrees(self)
    }
}

#[derive(Debug, Clone)]
pub struct CompositeHerdrSnapshotReader {
    tui: Option<HerdrSnapshotReader>,
    core: Option<HerdrCoreSnapshotReader>,
}

impl CompositeHerdrSnapshotReader {
    #[must_use]
    pub const fn new(
        tui: Option<HerdrSnapshotReader>,
        core: Option<HerdrCoreSnapshotReader>,
    ) -> Self {
        Self { tui, core }
    }

    #[must_use]
    pub fn for_runtimes(use_tui: bool, use_core: bool) -> Self {
        Self {
            tui: use_tui.then(HerdrSnapshotReader::new),
            core: use_core.then(HerdrCoreSnapshotReader::new),
        }
    }
}

impl HerdrSource for CompositeHerdrSnapshotReader {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.read_snapshot_with_worktrees()
            .map(|(snapshot, _)| snapshot)
    }

    fn read_recent_agent_output(&self, agent: &AgentSnapshot) -> Option<String> {
        match agent.terminal_id().runtime() {
            HerdrRuntime::Tui => self
                .tui
                .as_ref()
                .and_then(|reader| reader.read_recent_agent_output(agent)),
            HerdrRuntime::Core => self
                .core
                .as_ref()
                .and_then(|reader| reader.read_recent_agent_output(agent)),
        }
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        match (&self.tui, &self.core) {
            (Some(tui), None) => tui.read_snapshot_with_worktrees(),
            (None, Some(core)) => core.read_snapshot_with_worktrees(),
            (Some(tui), Some(core)) => {
                let core_res = core.read_snapshot_with_worktrees();
                let tui_res = tui.read_snapshot_with_worktrees();
                match (tui_res, core_res) {
                    (Ok((tui_snap, mut tui_trees)), Ok((core_snap, core_trees))) => {
                        let merged = HerdrSnapshot::merge(tui_snap, core_snap)?;
                        tui_trees.extend(core_trees);
                        tui_trees.sort_by(|left, right| left.workspace_id.cmp(&right.workspace_id));
                        Ok((merged, tui_trees))
                    }
                    (Err(_), Ok((mut core_snap, core_trees))) => {
                        core_snap.mark_runtime_unavailable(HerdrRuntime::Tui);
                        Ok((core_snap, core_trees))
                    }
                    (Ok((mut tui_snap, tui_trees)), Err(_)) => {
                        tui_snap.mark_runtime_unavailable(HerdrRuntime::Core);
                        Ok((tui_snap, tui_trees))
                    }
                    (Err(_), Err(core_err)) => Err(core_err),
                }
            }
            (None, None) => Err(HerdrError::InvalidConfig {
                field: "herdr_runtime",
                reason: "at least one Herdr runtime reader must be enabled",
            }),
        }
    }
}
