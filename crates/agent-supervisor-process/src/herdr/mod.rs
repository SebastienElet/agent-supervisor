mod control;
mod error;
mod model;
mod parse;
mod reader;
mod sessions;

pub use agent_supervisor_domain::{AgentStatus, HerdrId};
pub use control::{
    AgentStartRequest, DispatchPane, DispatchSession, DispatchSnapshot, DispatchWorkspace,
    HerdrCliAdapter, HerdrControlPort, HerdrWorkspacePort, PreparedWorktree,
    SystemHerdrWorkspaceAdapter, WorkspaceSummary, WorkspaceWorktree, WorktreeCreateOutcome,
    WorktreeTarget,
};
pub use error::HerdrError;
pub use model::{
    AgentSnapshot, AgentSnapshotInput, HerdrSnapshot, HerdrSnapshotInput, SnapshotCounters,
};
pub use parse::{MAX_SNAPSHOT_BYTES, parse_snapshot, parse_snapshot_str};
pub use reader::{
    DEFAULT_GIT_COMMAND_TIMEOUT, DEFAULT_GIT_DEADLINE, DEFAULT_TIMEOUT, HerdrSnapshotReader,
    READ_ONLY_ARGS,
};
pub use sessions::ActiveWorktree;

pub trait HerdrSource {
    /// Reads a validated read-only Herdr snapshot.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if execution or snapshot validation fails.
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError>;

    #[must_use]
    fn read_recent_agent_output(&self, _agent: &AgentSnapshot) -> Option<String> {
        None
    }

    /// Reads a validated snapshot alongside active worktree checkout descriptors.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if execution or snapshot validation fails.
    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Ok((self.read_snapshot()?, Vec::new()))
    }
}

impl HerdrSource for HerdrSnapshotReader {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Self::read_snapshot(self)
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
