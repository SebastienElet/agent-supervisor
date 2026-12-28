use agent_supervisor_domain::{
    CommitSha, EventId, ProviderCircuit, RepositoryId, Timestamp,
    profile::{ResolvedProfile, validate_definition},
};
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
    #[serde(
        default,
        skip_serializing_if = "crate::loop_detection::LoopDetectionState::is_empty"
    )]
    pub loop_detection: crate::loop_detection::LoopDetectionState,
    #[serde(
        default,
        skip_serializing_if = "crate::outcome_metrics::OutcomeMetricsState::is_empty"
    )]
    pub outcome_metrics: crate::outcome_metrics::OutcomeMetricsState,
    #[serde(alias = "pr_fixes")]
    pub reviews: BTreeMap<String, Progress>,
    pub executions: BTreeMap<String, Execution>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub direct_reviews: BTreeMap<EventId, DirectReview>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub session_cleanups: BTreeMap<String, crate::cleanup::SessionCleanup>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub profiled_work: BTreeSet<String>,
    pub ci_attempts: BTreeMap<String, u8>,
    pub ci_failures: BTreeSet<String>,
    pub step_visits: BTreeMap<String, u32>,
    pub step_results: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(skip_serializing)]
    pub reservations: BTreeMap<String, Reservation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_circuits: BTreeMap<String, ProviderCircuit>,
    pub cooldowns: BTreeMap<String, Timestamp>,
    pub retry_after: BTreeMap<String, Timestamp>,
    pub paused_repositories: BTreeSet<RepositoryId>,
    pub handled_events: BTreeSet<String>,
    pub ignored_work: BTreeSet<String>,
    pub wakeups: Vec<Timestamp>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub linear_status_reservations: Vec<Timestamp>,
}

impl PlanState {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            incidents: crate::incidents::IncidentState::empty(),
            session_events: crate::session_events::SessionEventState::empty(),
            loop_detection: crate::loop_detection::LoopDetectionState::empty(),
            outcome_metrics: crate::outcome_metrics::OutcomeMetricsState::empty(),
            reviews: BTreeMap::new(),
            executions: BTreeMap::new(),
            direct_reviews: BTreeMap::new(),
            session_cleanups: BTreeMap::new(),
            profiled_work: BTreeSet::new(),
            ci_attempts: BTreeMap::new(),
            ci_failures: BTreeSet::new(),
            step_visits: BTreeMap::new(),
            step_results: BTreeMap::new(),
            reservations: BTreeMap::new(),
            provider_circuits: BTreeMap::new(),
            cooldowns: BTreeMap::new(),
            retry_after: BTreeMap::new(),
            paused_repositories: BTreeSet::new(),
            handled_events: BTreeSet::new(),
            ignored_work: BTreeSet::new(),
            wakeups: Vec::new(),
            linear_status_reservations: Vec::new(),
        }
    }

    #[must_use]
    pub fn ticket_start_already_closed(&self, work_id: &str) -> bool {
        self.session_cleanups
            .values()
            .any(|record| record.work_id == work_id && record.blocks_ticket_start())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectReview {
    pub reviewer: String,
    pub attempts: u8,
    pub step_result: String,
    pub verdict_observed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionConfirmation {
    pub observed_at: Timestamp,
    pub completion_seq: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ResolvedProfile>,
    pub decision_id: String,
    pub workflow: String,
    pub step: String,
    pub terminal_id: String,
    pub before_seq: u64,
    pub before_completion: Option<u64>,
    pub submitted: bool,
    pub verified: bool,
    pub expects_pr: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<CompletionConfirmation>,
}

impl Execution {
    pub fn clear_completion_observation(&mut self) {
        self.completion = None;
    }

    #[must_use]
    pub fn is_completion_confirmed(&self) -> bool {
        self.completion
            .as_ref()
            .is_some_and(|completion| completion.confirmed)
    }

    pub(crate) fn valid_binding(
        &self,
        work: &str,
        profile_recorded: bool,
        updated_at: &Timestamp,
    ) -> bool {
        let valid_completion = self.completion.as_ref().is_none_or(|completion| {
            self.verified
                && &completion.observed_at <= updated_at
                && Some(completion.completion_seq) > self.before_completion
        });
        !work.trim().is_empty()
            && crate::store::DecisionId::parse(&self.decision_id).is_ok()
            && !self.workflow.trim().is_empty()
            && !self.step.trim().is_empty()
            && (!self.submitted || !self.terminal_id.trim().is_empty())
            && (!self.verified || self.submitted)
            && valid_completion
            && self.profile.as_ref().is_none_or(|profile| {
                profile_recorded
                    && !profile.origin.trim().is_empty()
                    && validate_definition(&profile.name, &profile.definition).is_ok()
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
