use super::{
    Candidate, CapacityCaps, CapacityCounters, PlanInput, PlannedItem, Reason, RepositoryRule,
    StepScores,
};
use crate::{
    run::WakeupPolicy,
    state::{RepositoryId, Timestamp},
};
use agent_supervisor_planning as planning;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanPolicy {
    #[serde(skip)]
    pub only_work: Option<String>,
    pub repositories: BTreeMap<RepositoryId, RepositoryRule>,
    pub caps: CapacityCaps,
    pub step_scores: StepScores,
    #[serde(skip)]
    pub workflow_resolutions: BTreeMap<RepositoryId, crate::config::WorkflowResolution>,
    pub workflow_priorities: BTreeMap<RepositoryId, BTreeMap<String, i64>>,
    pub linear_targets: BTreeMap<String, Vec<RepositoryId>>,
    #[serde(default)]
    pub wakeup: WakeupPolicy,
    pub webhook_retry: crate::webhook::DecisionRetryPolicy,
}

impl PlanPolicy {
    pub(crate) fn candidate_repository<'a>(
        &'a self,
        candidate: &'a Candidate,
    ) -> Option<&'a RepositoryId> {
        self.planning().candidate_repository(candidate)
    }

    pub(super) fn planning(&self) -> planning::PlanPolicy<'_> {
        planning::PlanPolicy {
            only_work: self.only_work.as_deref(),
            repositories: &self.repositories,
            caps: self.caps,
            step_scores: self.step_scores,
            workflow_priorities: &self.workflow_priorities,
            linear_targets: &self.linear_targets,
            wakeup: &self.wakeup,
        }
    }
}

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
    pub pr_fixes: BTreeMap<String, crate::forge::Progress>,
    pub executions: BTreeMap<String, crate::run::dispatch::Execution>,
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
    pub(super) fn planning(&self) -> planning::PlanState<'_> {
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub items: Vec<PlannedItem>,
    #[serde(default)]
    pub capacity: CapacityCounters,
    #[serde(default)]
    pub input: Option<PlanInput>,
}

impl Plan {
    pub fn selected(&self) -> impl Iterator<Item = &Candidate> {
        self.items
            .iter()
            .filter(|item| item.reason == Reason::Selected)
            .map(|item| &item.candidate)
    }
}
