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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<crate::config::ResolvedProfile>,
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

impl Execution {
    pub(crate) fn valid_binding(&self, work: &str, profile_recorded: bool) -> bool {
        !work.trim().is_empty()
            && crate::store::DecisionId::parse(&self.decision_id).is_ok()
            && !self.workflow.trim().is_empty()
            && !self.step.trim().is_empty()
            && (!self.submitted || !self.terminal_id.trim().is_empty())
            && (!self.verified || self.submitted)
            && self.profile.as_ref().is_none_or(|profile| {
                profile_recorded
                    && !profile.origin.trim().is_empty()
                    && crate::config::validate_profile_definition(
                        &profile.name,
                        &profile.definition,
                    )
                    .is_ok()
            })
    }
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
