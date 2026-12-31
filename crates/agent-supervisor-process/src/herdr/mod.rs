mod control;
mod core;
mod error;
mod model;
mod parse;
mod reader;
mod sessions;

pub use agent_supervisor_domain::{AgentStatus, HerdrId, HerdrRuntime};
pub use control::{
    AgentStartRequest, AgentStartResult, DispatchPane, DispatchSession, DispatchSnapshot,
    DispatchWorkspace, HERDR_AGENT_NAME_TAKEN_CODE, HerdrCliAdapter, HerdrControlError,
    HerdrControlPort, HerdrWorkspacePort, PreparedWorktree, StartedAgent,
    SystemHerdrWorkspaceAdapter, WorkspaceSummary, WorkspaceWorktree, WorktreeCreateOutcome,
    WorktreeTarget,
};
pub use core::{
    CompositeHerdrSnapshotReader, HerdrCoreControlAdapter, HerdrCoreSnapshotReader,
    HerdrCoreWorkspaceAdapter, MultiRuntimeHerdrWorkspaceAdapter, build_core_agent_argv,
    resolve_worktree_checkout_path,
};
pub use error::HerdrError;
pub use model::{
    AgentSnapshot, AgentSnapshotInput, HerdrSnapshot, HerdrSnapshotInput, SnapshotCounters,
};
pub use parse::{MAX_SNAPSHOT_BYTES, parse_snapshot, parse_snapshot_str};
pub use reader::{HerdrSnapshotReader, READ_ONLY_ARGS};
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
