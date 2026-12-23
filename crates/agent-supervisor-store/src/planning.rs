use crate::state::{CommitSha, RepositoryId, Timestamp};
use agent_supervisor_planning as planning;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReservationDelivery {
    Starting,
    Dispatched,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    pub delivery: ReservationDelivery,
    pub candidate_id: String,
    pub work_id: String,
    pub repository: RepositoryId,
    pub reserved_at: Timestamp,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanState {
    pub incidents: crate::incidents::IncidentState,
    #[serde(
        default,
        skip_serializing_if = "crate::session_events::SessionEventState::is_empty"
    )]
    pub session_events: crate::session_events::SessionEventState,
    pub pr_reviews: BTreeMap<String, Progress>,
    pub executions: BTreeMap<String, Execution>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub profiled_work: BTreeSet<String>,
    pub ci_attempts: BTreeMap<String, u8>,
    pub ci_failures: BTreeSet<String>,
    pub step_visits: BTreeMap<String, u32>,
    pub step_results: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(skip_serializing)]
    pub reservations: BTreeMap<String, Reservation>,
    pub cooldowns: BTreeMap<String, Timestamp>,
    pub retry_after: BTreeMap<String, Timestamp>,
    pub paused_repositories: BTreeSet<RepositoryId>,
    pub handled_events: BTreeSet<String>,
    pub ignored_work: BTreeSet<String>,
    pub wakeups: Vec<Timestamp>,
}

impl PlanState {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            incidents: crate::incidents::IncidentState::empty(),
            session_events: crate::session_events::SessionEventState::empty(),
            pr_reviews: BTreeMap::new(),
            executions: BTreeMap::new(),
            profiled_work: BTreeSet::new(),
            ci_attempts: BTreeMap::new(),
            ci_failures: BTreeSet::new(),
            step_visits: BTreeMap::new(),
            step_results: BTreeMap::new(),
            reservations: BTreeMap::new(),
            cooldowns: BTreeMap::new(),
            retry_after: BTreeMap::new(),
            paused_repositories: BTreeSet::new(),
            handled_events: BTreeSet::new(),
            ignored_work: BTreeSet::new(),
            wakeups: Vec::new(),
        }
    }

    #[must_use]
    pub fn planning(&self) -> planning::PlanState<'_> {
        planning::PlanState {
            cooldowns: &self.cooldowns,
            retry_after: &self.retry_after,
            paused_repositories: &self.paused_repositories,
            handled_events: &self.handled_events,
            ignored_work: &self.ignored_work,
            wakeups: &self.wakeups,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<crate::profile::ResolvedProfile>,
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
                    && crate::profile::validate_definition(&profile.name, &profile.definition)
                        .is_ok()
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evaluation {
    pub head: CommitSha,
    pub needs_fix: bool,
    pub changes: String,
    pub tests: String,
    pub caveats: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Progress {
    pub started: bool,
    pub evaluation: Option<Evaluation>,
    pub completed: Vec<Permission>,
    pub intent: Option<String>,
}

pub use agent_supervisor_domain::Permission;
