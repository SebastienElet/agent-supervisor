use super::{Dependency, ForgeRequest, Readiness, StepScores, StepTrigger};
use crate::{
    run::WakeupPolicy,
    state::{RepositoryId, Timestamp},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum Priority {
    P0,
    P1,
    #[default]
    P2,
    P3,
}

impl Priority {
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "p0" | "urgent" => Some(Self::P0),
            "p1" | "high" => Some(Self::P1),
            "p2" | "normal" | "medium" => Some(Self::P2),
            "p3" | "low" => Some(Self::P3),
            _ => None,
        }
    }

    #[must_use]
    pub fn resolve(native: Option<Self>, labels: &[String]) -> Self {
        native.unwrap_or_else(|| {
            labels
                .iter()
                .filter_map(|label| match label.trim().to_ascii_uppercase().as_str() {
                    "P0" | "URGENT" => Some(Self::P0),
                    "P1" => Some(Self::P1),
                    "P2" => Some(Self::P2),
                    "P3" => Some(Self::P3),
                    _ => None,
                })
                .min()
                .unwrap_or_default()
        })
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanPolicy {
    #[serde(skip)]
    pub only_work: Option<String>,
    pub repositories: BTreeMap<RepositoryId, RepositoryRule>,
    pub caps: CapacityCaps,
    pub step_scores: StepScores,
    #[serde(skip)]
    pub profile_workflows: BTreeMap<RepositoryId, crate::config::WorkflowResolution>,
    pub workflow_priorities: BTreeMap<RepositoryId, BTreeMap<String, i64>>,
    pub linear_targets: BTreeMap<String, Vec<RepositoryId>>,
    #[serde(default)]
    pub wakeup: WakeupPolicy,
    pub webhook_retry: crate::webhook::DecisionRetryPolicy,
}

impl PlanPolicy {
    pub(super) fn linear_target(&self, work_id: &str) -> Option<&RepositoryId> {
        let mut targets = self.linear_targets.get(work_id)?.iter();
        let first = targets.next()?;
        targets.all(|target| target == first).then_some(first)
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
    pub structured: bool,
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanSnapshot {
    pub candidates: Vec<Candidate>,
    pub workload: Vec<Workload>,
    pub quota_used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_routes: BTreeMap<String, ProfileRoute>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileRoute {
    pub profile: crate::config::ResolvedProfile,
    pub quota_used_percent: Option<f64>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Reason {
    Selected,
    WaitingForCi,
    Blocked,
    ReviewNotRequested,
    Observe,
    NotAssigned,
    AssignedElsewhere,
    NoAgent,
    NeedsDesign,
    NeedsTriage,
    Closed,
    LinkedPr,
    ActiveSession,
    DependencyOpen,
    DependencyConfirmation,
    RunningDependencyConflict,
    Degraded,
    Paused,
    Handled,
    Ignored,
    Reserved,
    Cooldown,
    Retry,
    QuotaUnknown,
    QuotaExceeded,
    OutsideWindow,
    Debounce,
    HourlyCap,
    ManualOverflow,
    ActiveCapacity,
    OpenTaskCapacity,
    RepositoryCapacity,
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
            Self::Observe => "OBSERVE",
            Self::NotAssigned => "NOT_ASSIGNED",
            Self::AssignedElsewhere => "ASSIGNED_ELSEWHERE",
            Self::NoAgent => "NO_AGENT",
            Self::NeedsDesign => "NEEDS_DESIGN",
            Self::NeedsTriage => "NEEDS_TRIAGE",
            Self::Closed => "CLOSED",
            Self::LinkedPr => "LINKED_PR",
            Self::ActiveSession => "ACTIVE_SESSION",
            Self::DependencyOpen => "DEPENDENCY_OPEN",
            Self::DependencyConfirmation => "DEPENDENCY_CONFIRMATION",
            Self::RunningDependencyConflict => "RUNNING_DEPENDENCY_CONFLICT",
            Self::Degraded => "DEGRADED",
            Self::Paused => "PAUSED",
            Self::Handled => "HANDLED",
            Self::Ignored => "IGNORED",
            Self::Reserved => "RESERVED",
            Self::Cooldown => "COOLDOWN",
            Self::Retry => "RETRY",
            Self::QuotaUnknown => "QUOTA_UNKNOWN",
            Self::QuotaExceeded => "QUOTA_EXCEEDED",
            Self::OutsideWindow => "OUTSIDE_WINDOW",
            Self::Debounce => "DEBOUNCE",
            Self::HourlyCap => "HOURLY_CAP",
            Self::ManualOverflow => "MANUAL_OVERFLOW",
            Self::ActiveCapacity => "ACTIVE_CAPACITY",
            Self::OpenTaskCapacity => "OPEN_TASK_CAPACITY",
            Self::RepositoryCapacity => "REPOSITORY_CAPACITY",
            Self::PassCapacity => "PASS_CAPACITY",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedItem {
    pub candidate: Candidate,
    pub reason: Reason,
    #[serde(default)]
    pub explanation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<crate::config::ResolvedProfile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub items: Vec<PlannedItem>,
    #[serde(default)]
    pub capacity: super::CapacityCounters,
    #[serde(default)]
    pub input: Option<super::PlanInput>,
}

impl Plan {
    pub fn selected(&self) -> impl Iterator<Item = &Candidate> {
        self.items
            .iter()
            .filter(|item| item.reason == Reason::Selected)
            .map(|item| &item.candidate)
    }
}
