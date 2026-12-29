use std::collections::BTreeMap;

use agent_supervisor_config::{GithubLifecycleMode, WorkflowResolution};
use agent_supervisor_domain::{ProviderPoolPolicy, RepositoryId};
use agent_supervisor_planning::{
    self as planning, Candidate, CapacityCaps, CapacityCounters, Reason, RepositoryRule,
    StepScores, wakeup::WakeupPolicy,
};
use serde::{Deserialize, Serialize};

use super::{PlanInput, PlannedItem};
use crate::webhook::DecisionRetryPolicy;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedCap {
    pub value: usize,
    pub origin: String,
}

impl Default for ResolvedCap {
    fn default() -> Self {
        Self {
            value: CapacityCaps::default().new_starts_per_pass,
            origin: "default".to_owned(),
        }
    }
}

#[must_use]
pub(crate) fn resolve_new_starts_per_pass(
    planning_cap: Option<usize>,
    workflow_cap: Option<(usize, &str)>,
) -> ResolvedCap {
    match (planning_cap, workflow_cap) {
        (Some(planning), Some((workflow, origin))) if workflow < planning => ResolvedCap {
            value: workflow,
            origin: origin.to_owned(),
        },
        (Some(planning), _) => ResolvedCap {
            value: planning,
            origin: "planning.caps".to_owned(),
        },
        (None, Some((workflow, origin))) => ResolvedCap {
            value: workflow,
            origin: origin.to_owned(),
        },
        (None, None) => ResolvedCap::default(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanPolicy {
    #[serde(skip)]
    pub only_work: Option<String>,
    pub repositories: BTreeMap<RepositoryId, RepositoryRule>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub repository_forges: BTreeMap<RepositoryId, agent_supervisor_domain::Forge>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub github_lifecycle_modes: BTreeMap<RepositoryId, GithubLifecycleMode>,
    pub caps: CapacityCaps,
    #[serde(skip)]
    pub new_starts_per_pass_origin: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_pools: BTreeMap<String, ProviderPoolPolicy>,
    pub step_scores: StepScores,
    #[serde(skip)]
    pub workflow_resolutions: BTreeMap<RepositoryId, WorkflowResolution>,
    pub workflow_priorities: BTreeMap<RepositoryId, BTreeMap<String, i64>>,
    pub linear_targets: BTreeMap<String, Vec<RepositoryId>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub linear_team_targets: BTreeMap<String, RepositoryId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linear_post_merge_validation_labels: Vec<String>,
    #[serde(default)]
    pub wakeup: WakeupPolicy,
    pub webhook_retry: DecisionRetryPolicy,
}

impl PlanPolicy {
    #[must_use]
    pub(crate) fn github_lifecycle_mode(&self, repository: &RepositoryId) -> GithubLifecycleMode {
        self.github_lifecycle_modes
            .get(repository)
            .copied()
            .unwrap_or_default()
    }

    #[must_use]
    pub fn is_github_pilot(&self, repository: &RepositoryId) -> bool {
        self.github_lifecycle_mode(repository) == GithubLifecycleMode::Pilot
    }

    #[must_use]
    pub(crate) fn has_github_shadow_repos(&self) -> bool {
        self.github_lifecycle_modes
            .values()
            .any(|mode| *mode == GithubLifecycleMode::Shadow)
    }

    #[must_use]
    pub(crate) fn has_github_pilot_repos(&self) -> bool {
        self.github_lifecycle_modes
            .values()
            .any(|mode| *mode == GithubLifecycleMode::Pilot)
    }

    #[must_use]
    pub fn new_starts_per_pass(&self) -> ResolvedCap {
        ResolvedCap {
            value: self.caps.new_starts_per_pass,
            origin: self.effective_new_starts_per_pass_origin().to_owned(),
        }
    }

    #[must_use]
    pub fn effective_new_starts_per_pass_origin(&self) -> &str {
        self.new_starts_per_pass_origin
            .as_deref()
            .unwrap_or_else(|| {
                if self.caps.new_starts_per_pass == CapacityCaps::default().new_starts_per_pass {
                    "default"
                } else {
                    "planning.caps"
                }
            })
    }

    #[must_use]
    pub(crate) fn explicit_planning_new_starts_per_pass(&self) -> Option<usize> {
        match self.new_starts_per_pass_origin.as_deref() {
            Some("planning.caps") => Some(self.caps.new_starts_per_pass),
            Some(_) => None,
            None => (self.caps.new_starts_per_pass != CapacityCaps::default().new_starts_per_pass)
                .then_some(self.caps.new_starts_per_pass),
        }
    }

    pub(crate) fn candidate_repository<'a>(
        &'a self,
        candidate: &'a Candidate,
    ) -> Option<&'a RepositoryId> {
        self.planning().candidate_repository(candidate)
    }

    #[must_use]
    pub fn review_yield(
        &self,
        repository: &RepositoryId,
    ) -> agent_supervisor_config::ReviewYieldPolicy {
        self.workflow_resolutions.get(repository).map_or(
            agent_supervisor_config::ReviewYieldPolicy::Disabled,
            |entry| entry.resolved.review_yield,
        )
    }

    #[must_use]
    pub fn requested_reviewer(&self, repository: &RepositoryId) -> Option<&str> {
        let resolved = self
            .workflow_resolutions
            .get(repository)
            .map(|entry| &entry.resolved);
        resolved
            .and_then(|resolved| {
                resolved
                    .review
                    .as_ref()
                    .map(|review| review.reviewer.as_str())
            })
            .or_else(|| self.repositories.get(repository)?.user.as_deref())
            .or_else(|| {
                let resolved = resolved?;
                let direct_review = resolved
                    .workflows
                    .values()
                    .flat_map(|workflow| workflow.steps.values())
                    .any(|step| {
                        step.action == Some(agent_supervisor_config::Action::Agent)
                            && step
                                .on
                                .iter()
                                .flatten()
                                .any(|event| event == "review_requested")
                    });
                resolved.forge_account.as_deref().filter(|_| direct_review)
            })
    }

    pub(crate) fn linear_target(&self, work_id: &str) -> Option<&RepositoryId> {
        self.planning().linear_target(work_id)
    }

    #[must_use]
    pub(crate) fn has_post_merge_validation_label(&self, labels: &[String]) -> bool {
        if self.linear_post_merge_validation_labels.is_empty() {
            labels.iter().any(|label| {
                label.eq_ignore_ascii_case(
                    agent_supervisor_config::DEFAULT_POST_MERGE_VALIDATION_LABEL,
                )
            })
        } else {
            labels.iter().any(|label| {
                self.linear_post_merge_validation_labels
                    .iter()
                    .any(|configured| label.eq_ignore_ascii_case(configured))
            })
        }
    }

    #[must_use]
    pub(crate) fn is_post_merge_validation_request(
        &self,
        ticket: &agent_supervisor_domain::Ticket,
    ) -> bool {
        ticket.tracker() == agent_supervisor_domain::Tracker::Linear
            && ticket.state().as_str() == "in_progress"
            && self.has_post_merge_validation_label(&ticket.scheduling().labels)
    }

    pub(super) fn planning(&self) -> planning::PlanPolicy<'_> {
        planning::PlanPolicy {
            only_work: self.only_work.as_deref(),
            repositories: &self.repositories,
            caps: self.caps,
            provider_pools: &self.provider_pools,
            step_scores: self.step_scores,
            workflow_priorities: &self.workflow_priorities,
            linear_targets: &self.linear_targets,
            linear_team_targets: &self.linear_team_targets,
            wakeup: &self.wakeup,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub items: Vec<PlannedItem>,
    #[serde(default)]
    pub capacity: CapacityCounters,
    #[serde(default)]
    pub new_starts_per_pass: ResolvedCap,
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
