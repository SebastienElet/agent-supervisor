use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandledGuard {
    FinishedWithoutPr,
    AwaitingHuman,
    DecisionSent,
    DecisionClaimed,
    PostMergeValidation,
    MergedPr,
    CleanupPending,
    CleanupClosed,
    PersistedEvent,
    StoredPlan,
}

impl HandledGuard {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FinishedWithoutPr => "finished_without_pr",
            Self::AwaitingHuman => "awaiting_human",
            Self::DecisionSent => "decision_sent",
            Self::DecisionClaimed => "decision_claimed",
            Self::PostMergeValidation => "post_merge_validation",
            Self::MergedPr => "merged_pr",
            Self::CleanupPending => "cleanup_pending",
            Self::CleanupClosed => "cleanup_closed",
            Self::PersistedEvent => "persisted_event",
            Self::StoredPlan => "stored_plan",
        }
    }
}

pub fn record_handled_guard(
    guards: &mut BTreeMap<String, HandledGuard>,
    key: String,
    guard: HandledGuard,
) {
    guards
        .entry(key)
        .and_modify(|existing| {
            if guard < *existing {
                *existing = guard;
            }
        })
        .or_insert(guard);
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
