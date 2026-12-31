use agent_supervisor_domain::{
    CommitSha, EventId, Forge, HerdrId, HerdrRuntime, NonEmptyText, ProviderCircuit,
    PullRequestKey, RepositoryId, Timestamp,
    profile::{ResolvedProfile, validate_definition},
};
use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use crate::store::DecisionId;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LegacyReservations;

impl<'de> Deserialize<'de> for LegacyReservations {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let _ = IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanState {
    #[serde(default, skip_serializing)]
    pub incidents: crate::incidents::IncidentState,
    #[serde(default, skip_serializing)]
    pub session_events: crate::session_events::SessionEventConfig,
    #[serde(default, skip_serializing)]
    pub loop_detection: crate::loop_detection::LoopDetectionState,
    #[serde(default, skip_serializing)]
    pub outcome_metrics: crate::outcome_metrics::OutcomeMetricsConfig,
    #[serde(alias = "pr_fixes")]
    pub reviews: BTreeMap<String, Progress>,
    pub executions: BTreeMap<String, Execution>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub direct_reviews: BTreeMap<EventId, DirectReview>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub post_merge_validations: BTreeMap<String, PostMergeValidation>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub session_cleanups: BTreeMap<String, crate::cleanup::SessionCleanup>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub worktree_collisions: BTreeMap<DecisionId, WorktreeCollision>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub claude_sessions: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unconfirmed_entry_skills: BTreeSet<String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub profiled_work: BTreeSet<String>,
    pub ci_attempts: BTreeMap<String, u8>,
    pub ci_failures: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ci_log_diagnostics: BTreeMap<String, String>,
    pub step_visits: BTreeMap<String, u32>,
    pub step_results: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default, skip_serializing)]
    pub reservations: LegacyReservations,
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
            session_events: crate::session_events::SessionEventConfig,
            loop_detection: crate::loop_detection::LoopDetectionState::empty(),
            outcome_metrics: crate::outcome_metrics::OutcomeMetricsConfig,
            reviews: BTreeMap::new(),
            executions: BTreeMap::new(),
            direct_reviews: BTreeMap::new(),
            post_merge_validations: BTreeMap::new(),
            session_cleanups: BTreeMap::new(),
            worktree_collisions: BTreeMap::new(),
            claude_sessions: BTreeMap::new(),
            unconfirmed_entry_skills: BTreeSet::new(),
            profiled_work: BTreeSet::new(),
            ci_attempts: BTreeMap::new(),
            ci_failures: BTreeSet::new(),
            ci_log_diagnostics: BTreeMap::new(),
            step_visits: BTreeMap::new(),
            step_results: BTreeMap::new(),
            reservations: LegacyReservations,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeCollision {
    pub checkout_path: PathBuf,
    pub forge: Forge,
    pub repository: RepositoryId,
    pub expected_branch: NonEmptyText,
}

impl WorktreeCollision {
    #[must_use]
    pub fn valid_binding(&self) -> bool {
        self.checkout_path.is_absolute()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostMergeValidation {
    pub episode: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<DecisionId>,
}

impl PostMergeValidation {
    pub(crate) fn valid_binding(&self, work: &str) -> bool {
        !work.trim().is_empty() && self.episode > 0 && (self.active || self.decision_id.is_none())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectReviewContinuation {
    pub decision_id: DecisionId,
    pub source_decision_id: DecisionId,
    pub answer: NonEmptyText,
    pub authorized_at: Timestamp,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub consumed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectReviewStop {
    pub decision_id: DecisionId,
    pub terminal_id: HerdrId,
    pub stopped_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectReviewDisposition {
    pub decision_id: DecisionId,
    pub terminal_id: HerdrId,
    pub checkout_head: CommitSha,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_pr: Option<PullRequestKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<NonEmptyText>,
    pub disposed_at: Timestamp,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a reference"
)]
const fn is_zero_u8(value: &u8) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectReview {
    pub reviewer: String,
    pub attempts: u8,
    pub step_result: String,
    pub verdict_observed: bool,
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub recovery_attempts: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<DirectReviewContinuation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<DirectReviewStop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<DirectReviewDisposition>,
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
    #[serde(default, skip_serializing_if = "HerdrRuntime::is_tui")]
    pub runtime: HerdrRuntime,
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
        let valid_runtime = !self.submitted
            || HerdrId::parse(&self.terminal_id)
                .is_ok_and(|id| id.runtime() == self.runtime && !id.is_core_pending());
        !work.trim().is_empty()
            && crate::store::DecisionId::parse(&self.decision_id).is_ok()
            && !self.workflow.trim().is_empty()
            && !self.step.trim().is_empty()
            && (!self.submitted || !self.terminal_id.trim().is_empty())
            && valid_runtime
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
