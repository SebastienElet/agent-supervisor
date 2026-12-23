use std::{collections::BTreeMap, path::PathBuf};

use serde::Deserialize;

use agent_supervisor_domain::RepositoryId;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchConfig {
    pub config_dir: PathBuf,
    pub context: String,
    pub bot: Option<String>,
    pub repositories: BTreeMap<RepositoryId, PathBuf>,
}

pub use agent_supervisor_store::planning::Execution;

#[derive(Debug, Clone)]
pub struct Session {
    pub terminal_id: String,
    pub pane_id: String,
    pub agent: Option<String>,
    pub status: String,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
}

impl Session {
    pub(super) fn started(&self, execution: &Execution) -> bool {
        self.terminal_id == execution.terminal_id
            && (self.state_change_seq > execution.before_seq
                && matches!(self.status.as_str(), "working" | "blocked")
                || self.completion_seq > execution.before_completion)
    }
}
