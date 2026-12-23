use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{PlanPolicy, PlanSnapshot, PlannedItem, Reason, capacity::Capacity};
use agent_supervisor_domain::RepositoryId;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Counter {
    pub used: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CapacityCounters {
    pub active: Counter,
    #[serde(default)]
    pub manual: usize,
    pub open: Counter,
    pub wakeups: Counter,
    pub repositories: BTreeMap<RepositoryId, Counter>,
}

pub fn counters(
    capacity: &Capacity,
    policy: &PlanPolicy,
    gate: &crate::wakeup::WakeupGate,
) -> CapacityCounters {
    let (wakeups, hourly_cap) = match gate {
        crate::wakeup::WakeupGate::Allow {
            wakeups_in_last_hour,
            hourly_cap,
            ..
        } => (*wakeups_in_last_hour, *hourly_cap),
        crate::wakeup::WakeupGate::Defer(deferral) => {
            (deferral.wakeups_in_last_hour, deferral.hourly_cap)
        }
    };
    CapacityCounters {
        active: Counter {
            used: capacity.active,
            limit: policy.caps.active_agents,
        },
        manual: capacity.manual,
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

pub fn explanation<P>(
    item: &PlannedItem<P>,
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy,
    capacity: &Capacity,
) -> String {
    let base = base_explanation(item, snapshot, policy, capacity);
    if item.excluded() && item.reason != Reason::Handled {
        return base;
    }
    let Some(route) = snapshot.profile_routes.get(&item.candidate.id) else {
        return base;
    };
    let skipped = route
        .skipped
        .iter()
        .map(|entry| format!("{}: {}", entry.name, entry.reason.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    match (&route.selected_name, skipped.is_empty()) {
        (Some(selected), true) => format!("{base} (agent {selected})"),
        (Some(selected), false) => format!("{base} (agent {selected}; skipped {skipped})"),
        (None, false) => format!("{base} (no agent available; skipped {skipped})"),
        (None, true) => base,
    }
}

fn base_explanation<P>(
    item: &PlannedItem<P>,
    snapshot: &PlanSnapshot<P>,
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

impl<P> PlannedItem<P> {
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
