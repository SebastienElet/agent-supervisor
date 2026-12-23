use super::{
    Candidate, CapacityCaps, CapacityCounters, PlanInput, PlannedItem, Reason, RepositoryRule,
    StepScores,
};
use crate::{run::WakeupPolicy, state::RepositoryId};
use agent_supervisor_planning as planning;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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

pub use agent_supervisor_store::planning::{PlanState, Reservation, ReservationDelivery};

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
