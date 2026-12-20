use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::state::RepositoryId;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchConfig {
    pub config_dir: PathBuf,
    pub context: String,
    pub bot: Option<String>,
    pub repositories: BTreeMap<RepositoryId, PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub decision_id: String,
    pub workflow: String,
    pub step: String,
    pub terminal_id: String,
    pub before_seq: u64,
    pub before_completion: Option<u64>,
    pub submitted: bool,
    pub verified: bool,
    pub expects_pr: bool,
}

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
