use super::{Dependency, ForgeRequest, Priority, Readiness, StepScores, StepTrigger};
use crate::wakeup::WakeupPolicy;
use agent_supervisor_domain::{ProviderCircuit, ProviderPoolPolicy, RepositoryId, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepositoryPolicy {
    #[default]
    Observe,
    Assigned,
    Trusted,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepositoryRule {
    pub policy: RepositoryPolicy,
    pub user: Option<String>,
    pub active_cap: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CapacityCaps {
    pub active_agents: usize,
    pub open_tasks: usize,
    pub active_per_repo: usize,
    pub new_starts_per_pass: usize,
}

impl Default for CapacityCaps {
    fn default() -> Self {
        Self {
            active_agents: 3,
            open_tasks: 6,
            active_per_repo: 1,
            new_starts_per_pass: 1,
        }
    }
}

pub struct PlanPolicy<'a> {
    pub only_work: Option<&'a str>,
    pub repositories: &'a BTreeMap<RepositoryId, RepositoryRule>,
    pub caps: CapacityCaps,
    pub provider_pools: &'a BTreeMap<String, ProviderPoolPolicy>,
    pub step_scores: StepScores,
    pub workflow_priorities: &'a BTreeMap<RepositoryId, BTreeMap<String, i64>>,
    pub linear_targets: &'a BTreeMap<String, Vec<RepositoryId>>,
    pub linear_team_targets: &'a BTreeMap<String, RepositoryId>,
    pub wakeup: &'a WakeupPolicy,
}

impl<'a> PlanPolicy<'a> {
    #[must_use]
    pub fn candidate_repository(&self, candidate: &'a Candidate) -> Option<&'a RepositoryId> {
        if candidate.kind == CandidateKind::LinearIssue || candidate.repository.is_none() {
            self.linear_target(&candidate.work_id)
        } else {
            candidate.repository.as_ref()
        }
    }

    #[must_use]
    pub fn linear_target(&self, work_id: &str) -> Option<&'a RepositoryId> {
        if let Some(repositories) = self.linear_targets.get(work_id) {
            let mut targets = repositories.iter();
            let first = targets.next()?;
            return targets.all(|target| target == first).then_some(first);
        }
        let (team, number) = work_id.rsplit_once('-')?;
        if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        self.linear_team_targets.get(team)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Issue,
    LinearIssue,
    Review,
    CiFix,
    Resume,
    Cleanup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "snapshot facts are independent observations"
)]
pub struct Candidate {
    pub id: String,
    pub work_id: String,
    pub repository: Option<RepositoryId>,
    #[serde(default)]
    pub human_request: Option<ForgeRequest>,
    #[serde(default)]
    pub trigger: StepTrigger,
    #[serde(default)]
    pub readiness: Readiness,
    #[serde(default)]
    pub step_score: Option<i64>,
    pub kind: CandidateKind,
    pub issue: bool,
    pub resume_authorized: bool,
    #[serde(default)]
    pub priority: Priority,
    #[serde(alias = "created_at")]
    pub queued_at: Timestamp,
    pub author: Option<String>,
    pub assignees: Vec<String>,
    pub labels: Vec<String>,
    pub open: bool,
    pub linked_pr: bool,
    pub active_session: bool,
    pub metadata_complete: bool,
    pub dependencies: Vec<Dependency>,
    pub available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workload {
    pub work_id: String,
    pub repository: Option<RepositoryId>,
    pub active_slots: usize,
    pub manual_slots: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_pool: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(deserialize = "P: Deserialize<'de>"))]
pub struct PlanSnapshot<P> {
    pub candidates: Vec<Candidate>,
    pub workload: Vec<Workload>,
    pub quota_used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider_pool: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_routes: BTreeMap<String, ProfileRoute<P>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unresolved_workflow_events: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub non_launching_steps: BTreeMap<String, NonLaunchingStep>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub review_yield_details: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NonLaunchingAction {
    Wait,
    Human,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonLaunchingStep {
    pub action: NonLaunchingAction,
    pub workflow: String,
    pub step: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedProfile {
    pub name: String,
    pub provider_pool: String,
    pub reason: Reason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<Timestamp>,
}

impl std::fmt::Display for SkippedProfile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} ({}): {}",
            self.name,
            self.provider_pool,
            self.reason.as_str()
        )?;
        if let Some(detail) = &self.detail {
            write!(formatter, " ({detail})")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(deserialize = "P: Deserialize<'de>"))]
pub struct ProfileOption<P> {
    pub name: String,
    pub provider_pool: String,
    pub profile: P,
    pub quota_used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(deserialize = "P: Deserialize<'de>"))]
pub struct ProfileRoute<P> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<P>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_pool: Option<String>,
    pub quota_used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ProfileOption<P>>,
    #[serde(default)]
    pub ordered_fallback: bool,
}

pub struct PlanState<'a> {
    pub cooldowns: &'a BTreeMap<String, Timestamp>,
    pub retry_after: &'a BTreeMap<String, Timestamp>,
    pub provider_circuits: &'a BTreeMap<String, ProviderCircuit>,
    pub paused_repositories: &'a BTreeSet<RepositoryId>,
    pub handled_events: &'a BTreeSet<String>,
    pub closed_ticket_starts: &'a BTreeSet<String>,
    pub ignored_work: &'a BTreeSet<String>,
    pub wakeups: &'a [Timestamp],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Reason {
    Selected,
    WaitingForCi,
    Blocked,
    ReviewNotRequested,
    ReviewYielded,
    ReviewersIncomplete,
    ReviewOverlap,
    ReviewVerdictHuman,
    Observe,
    NotAssigned,
    AssignedElsewhere,
    NoAgent,
    NeedsDesign,
    NeedsTriage,
    Closed,
    LinkedPr,
    ActiveSession,
    #[serde(alias = "DEPENDENCY_OPEN")]
    WaitDependency,
    DependencyConfirmation,
    RunningDependencyConflict,
    Degraded,
    Paused,
    Handled,
    Ignored,
    Reserved,
    Cooldown,
    Retry,
    UnresolvedWorkflowStep,
    WorkflowWait,
    WorkflowHuman,
    QuotaUnknown,
    QuotaExceeded,
    OutsideWindow,
    Debounce,
    HourlyCap,
    ManualOverflow,
    ActiveCapacity,
    OpenTaskCapacity,
    RepositoryCapacity,
    ProviderCapacity,
    ProviderOutage,
    PassCapacity,
}

impl Reason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Selected => "SELECTED",
            Self::WaitingForCi => "WAITING_FOR_CI",
            Self::Blocked => "BLOCKED",
            Self::ReviewNotRequested => "REVIEW_NOT_REQUESTED",
            Self::ReviewYielded => "REVIEW_YIELDED",
            Self::ReviewersIncomplete => "REVIEWERS_INCOMPLETE",
            Self::ReviewOverlap => "REVIEW_OVERLAP",
            Self::ReviewVerdictHuman => "REVIEW_VERDICT_HUMAN",
            Self::Observe => "OBSERVE",
            Self::NotAssigned => "NOT_ASSIGNED",
            Self::AssignedElsewhere => "ASSIGNED_ELSEWHERE",
            Self::NoAgent => "NO_AGENT",
            Self::NeedsDesign => "NEEDS_DESIGN",
            Self::NeedsTriage => "NEEDS_TRIAGE",
            Self::Closed => "CLOSED",
            Self::LinkedPr => "LINKED_PR",
            Self::ActiveSession => "ACTIVE_SESSION",
            Self::WaitDependency => "WAIT_DEPENDENCY",
            Self::DependencyConfirmation => "DEPENDENCY_CONFIRMATION",
            Self::RunningDependencyConflict => "RUNNING_DEPENDENCY_CONFLICT",
            Self::Degraded => "DEGRADED",
            Self::Paused => "PAUSED",
            Self::Handled => "HANDLED",
            Self::Ignored => "IGNORED",
            Self::Reserved => "RESERVED",
            Self::Cooldown => "COOLDOWN",
            Self::Retry => "RETRY",
            Self::UnresolvedWorkflowStep => "UNRESOLVED_WORKFLOW_STEP",
            Self::WorkflowWait => "WORKFLOW_WAIT",
            Self::WorkflowHuman => "WORKFLOW_HUMAN",
            Self::QuotaUnknown => "QUOTA_UNKNOWN",
            Self::QuotaExceeded => "QUOTA_EXCEEDED",
            Self::OutsideWindow => "OUTSIDE_WINDOW",
            Self::Debounce => "DEBOUNCE",
            Self::HourlyCap => "HOURLY_CAP",
            Self::ManualOverflow => "MANUAL_OVERFLOW",
            Self::ActiveCapacity => "ACTIVE_CAPACITY",
            Self::OpenTaskCapacity => "OPEN_TASK_CAPACITY",
            Self::RepositoryCapacity => "REPOSITORY_CAPACITY",
            Self::ProviderCapacity => "PROVIDER_CAPACITY",
            Self::ProviderOutage => "PROVIDER_OUTAGE",
            Self::PassCapacity => "PASS_CAPACITY",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(deserialize = "P: Deserialize<'de>"))]
pub struct PlannedItem<P> {
    pub candidate: Candidate,
    pub reason: Reason,
    #[serde(default)]
    pub explanation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_pool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<P>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_profiles: Vec<SkippedProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan<P> {
    pub items: Vec<PlannedItem<P>>,
    pub capacity: super::CapacityCounters,
}
