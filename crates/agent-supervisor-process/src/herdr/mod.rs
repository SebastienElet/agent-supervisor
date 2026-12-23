mod error;
mod model;
mod parse;
mod reader;
mod sessions;

pub use agent_supervisor_domain::{AgentStatus, HerdrId};
pub use error::HerdrError;
pub use model::{
    AgentSnapshot, AgentSnapshotInput, HerdrSnapshot, HerdrSnapshotInput, SnapshotCounters,
};
pub use parse::{MAX_SNAPSHOT_BYTES, parse_snapshot, parse_snapshot_str};
pub use reader::{DEFAULT_TIMEOUT, HerdrSnapshotReader, READ_ONLY_ARGS};

pub trait HerdrSource {
    /// Reads a validated read-only Herdr snapshot.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if execution or snapshot validation fails.
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError>;
}

impl HerdrSource for HerdrSnapshotReader {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Self::read_snapshot(self)
    }
}
