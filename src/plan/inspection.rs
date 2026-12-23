use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{PlanPolicy, PlanSnapshot, PlanState, PlannedItem, Reason, capacity::Capacity};
use crate::state::{RepositoryId, Timestamp};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanInput {
    pub snapshot: PlanSnapshot,
    pub policy: PlanPolicy,
    pub state: PlanState,
    pub evaluated_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Counter {
    pub used: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CapacityCounters {
    pub active: Counter,
    pub open: Counter,
    pub wakeups: Counter,
    pub repositories: BTreeMap<RepositoryId, Counter>,
}

pub(super) fn counters(
    capacity: &Capacity,
    policy: &PlanPolicy,
    gate: &crate::run::WakeupGate,
) -> CapacityCounters {
    let (wakeups, hourly_cap) = match gate {
        crate::run::WakeupGate::Allow {
            wakeups_in_last_hour,
            hourly_cap,
            ..
        } => (*wakeups_in_last_hour, *hourly_cap),
        crate::run::WakeupGate::Defer(deferral) => {
            (deferral.wakeups_in_last_hour, deferral.hourly_cap)
        }
    };
    CapacityCounters {
        active: Counter {
            used: capacity.active,
            limit: policy.caps.active_agents,
        },
        open: Counter {
            used: capacity.tasks.len(),
            limit: policy.caps.open_tasks,
        },
        wakeups: Counter {
            used: wakeups,
            limit: hourly_cap,
        },
        repositories: policy
            .repositories
            .keys()
            .chain(capacity.per_repo.keys())
            .map(|repo| {
                (
                    repo.clone(),
                    Counter {
                        used: capacity.per_repo.get(repo).copied().unwrap_or_default(),
                        limit: super::capacity::repo_cap(policy, repo),
                    },
                )
            })
            .collect(),
    }
}

pub(super) fn explanation(
    item: &PlannedItem,
    snapshot: &PlanSnapshot,
    policy: &PlanPolicy,
    capacity: &Capacity,
) -> String {
    match item.reason {
        Reason::Selected => "READY".to_owned(),
        Reason::UnresolvedWorkflowStep => snapshot
            .unresolved_workflow_events
            .get(&item.candidate.id)
            .map_or_else(
                || "EXCLUDED no resolved workflow step".to_owned(),
                |event| format!("EXCLUDED no resolved workflow step for {event}"),
            ),
        Reason::DependencyOpen
        | Reason::DependencyConfirmation
        | Reason::RunningDependencyConflict => {
            let dependencies = item
                .candidate
                .dependencies
                .iter()
                .filter(|dependency| {
                    dependency.resolution != super::DependencyResolution::Completed
                })
                .map(|dependency| dependency.key.clone())
                .collect::<Vec<_>>()
                .join(", ");
            format!("WAIT depends on {dependencies} ({})", item.reason.as_str())
        }
        Reason::RepositoryCapacity => item.candidate.repository.as_ref().map_or_else(
            || "WAIT repo busy".to_owned(),
            |repo| {
                format!(
                    "WAIT repo busy ({}/{})",
                    capacity.per_repo.get(repo).copied().unwrap_or_default(),
                    super::capacity::repo_cap(policy, repo)
                )
            },
        ),
        Reason::Blocked => "BLOCKED".to_owned(),
        Reason::NeedsTriage => "NEEDS_TRIAGE".to_owned(),
        Reason::WaitingForCi => "REVIEW · WAIT CI".to_owned(),
        Reason::ReviewNotRequested => "REVIEW · WAIT review request".to_owned(),
        reason @ (Reason::Observe
        | Reason::NotAssigned
        | Reason::AssignedElsewhere
        | Reason::NoAgent
        | Reason::NeedsDesign
        | Reason::Closed
        | Reason::LinkedPr
        | Reason::ActiveSession
        | Reason::Degraded
        | Reason::Paused
        | Reason::Handled
        | Reason::Ignored
        | Reason::Reserved
        | Reason::Cooldown
        | Reason::Retry
        | Reason::QuotaUnknown
        | Reason::QuotaExceeded
        | Reason::OutsideWindow
        | Reason::Debounce
        | Reason::HourlyCap
        | Reason::ManualOverflow
        | Reason::ActiveCapacity
        | Reason::OpenTaskCapacity
        | Reason::PassCapacity) => format!(
            "{} {}",
            if item.excluded() { "EXCLUDED" } else { "WAIT" },
            reason.as_str()
        ),
    }
}

impl PlannedItem {
    #[must_use]
    pub const fn excluded(&self) -> bool {
        matches!(
            self.reason,
            Reason::Observe
                | Reason::NotAssigned
                | Reason::AssignedElsewhere
                | Reason::NoAgent
                | Reason::Closed
                | Reason::LinkedPr
                | Reason::UnresolvedWorkflowStep
                | Reason::Handled
                | Reason::Ignored
        )
    }
}
