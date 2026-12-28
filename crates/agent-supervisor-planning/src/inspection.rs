use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{PlanPolicy, PlanSnapshot, PlanState, PlannedItem, Reason, capacity::Capacity};
use agent_supervisor_domain::{CircuitStatus, RepositoryId, Timestamp};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Counter {
    pub used: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderPoolStatus {
    pub used: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    pub circuit: CircuitStatus,
    #[serde(default)]
    pub probe_ready: bool,
    pub consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_work_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CapacityCounters {
    pub active: Counter,
    #[serde(default)]
    pub manual: usize,
    pub open: Counter,
    pub wakeups: Counter,
    pub repositories: BTreeMap<RepositoryId, Counter>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_pools: BTreeMap<String, ProviderPoolStatus>,
}

pub fn counters(
    capacity: &Capacity,
    policy: &PlanPolicy,
    state: &PlanState,
    now: &Timestamp,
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
    let pool_names: BTreeSet<&String> = policy
        .provider_pools
        .keys()
        .chain(
            state
                .provider_circuits
                .iter()
                .filter(|(_, circuit)| !circuit.is_clean())
                .map(|(name, _)| name),
        )
        .collect();
    let provider_pools = pool_names
        .into_iter()
        .map(|pool| {
            let circuit = state.provider_circuits.get(pool);
            let status = circuit.map_or(CircuitStatus::Closed, |entry| entry.status);
            let probe_ready = circuit.is_some_and(|entry| entry.is_probe_ready(now));
            let next_retry_at = circuit
                .filter(|entry| entry.is_in_cooldown(now))
                .and_then(|entry| entry.cooldown_until.clone());
            let reason = circuit.and_then(|entry| {
                if entry.status == CircuitStatus::Closed {
                    None
                } else {
                    Some(
                        entry
                            .last_failure_class
                            .map_or("provider_outage", |class| class.as_str())
                            .to_owned(),
                    )
                }
            });
            (
                pool.clone(),
                ProviderPoolStatus {
                    used: capacity.per_pool.get(pool).copied().unwrap_or_default(),
                    limit: policy
                        .provider_pools
                        .get(pool)
                        .and_then(|entry| entry.active_agents),
                    circuit: status,
                    probe_ready,
                    consecutive_failures: circuit.map_or(0, |entry| entry.consecutive_failures),
                    reason,
                    next_retry_at,
                    probe_work_id: circuit.and_then(|entry| entry.probe_work_id.clone()),
                },
            )
        })
        .collect();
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
        provider_pools,
    }
}

pub fn explanation<P>(
    item: &PlannedItem<P>,
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy,
    state: &PlanState,
    capacity: &Capacity,
    selected_name: Option<&str>,
    is_recovery_probe: bool,
) -> String {
    let base = base_explanation(item, snapshot, policy, state, capacity, is_recovery_probe);
    if item.excluded() && item.reason != Reason::Handled {
        return base;
    }
    let skipped = item
        .skipped_profiles
        .iter()
        .map(|entry| format!("{}: {}", entry.name, entry.reason.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    match (selected_name, skipped.is_empty()) {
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
    state: &PlanState,
    capacity: &Capacity,
    is_recovery_probe: bool,
) -> String {
    match item.reason {
        Reason::Selected => {
            if is_recovery_probe && let Some(pool) = item.provider_pool.as_deref() {
                format!("READY (recovery probe for pool {pool})")
            } else {
                "READY".to_owned()
            }
        }
        Reason::UnresolvedWorkflowStep => snapshot
            .unresolved_workflow_events
            .get(&item.candidate.id)
            .map_or_else(
                || "EXCLUDED no resolved workflow step".to_owned(),
                |event| format!("EXCLUDED no resolved workflow step for {event}"),
            ),
        Reason::WorkflowWait | Reason::WorkflowHuman => non_launching_explanation(item, snapshot),
        Reason::WaitDependency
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
        Reason::ProviderCapacity => item.provider_pool.as_deref().map_or_else(
            || "WAIT provider pool busy".to_owned(),
            |pool| {
                let used = capacity.per_pool.get(pool).copied().unwrap_or_default();
                policy
                    .provider_pools
                    .get(pool)
                    .and_then(|entry| entry.active_agents)
                    .map_or_else(
                        || format!("WAIT provider pool {pool} busy"),
                        |limit| format!("WAIT provider pool {pool} busy ({used}/{limit})"),
                    )
            },
        ),
        Reason::ProviderOutage => provider_outage_explanation(item, state, capacity),
        Reason::Retry => retry_explanation(item, state),
        Reason::Blocked => "BLOCKED".to_owned(),
        Reason::ReviewVerdictHuman => "HUMAN no verified verdict for the reviewed head".to_owned(),
        Reason::ReviewYielded | Reason::ReviewersIncomplete | Reason::ReviewOverlap => {
            review_yield_explanation(item, snapshot)
        }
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

fn review_yield_explanation<P>(item: &PlannedItem<P>, snapshot: &PlanSnapshot<P>) -> String {
    let detail = snapshot.review_yield_details.get(&item.candidate.id);
    match item.reason {
        Reason::ReviewYielded => detail.map_or_else(
            || "REVIEW · YIELDED to other assigned reviewer".to_owned(),
            |text| format!("REVIEW · YIELDED ({text})"),
        ),
        Reason::ReviewersIncomplete => detail.map_or_else(
            || "REVIEW · DEFERRED reviewer assignments incomplete; waiting to verify".to_owned(),
            |text| format!("REVIEW · DEFERRED ({text})"),
        ),
        Reason::ReviewOverlap => detail.map_or_else(
            || "HUMAN reviewer overlap during active review; automated retries paused".to_owned(),
            |text| {
                format!(
                    "HUMAN reviewer overlap during active review ({text}); automated retries paused"
                )
            },
        ),
        Reason::Selected
        | Reason::WaitingForCi
        | Reason::Blocked
        | Reason::ReviewNotRequested
        | Reason::ReviewVerdictHuman
        | Reason::Observe
        | Reason::NotAssigned
        | Reason::AssignedElsewhere
        | Reason::NoAgent
        | Reason::NeedsDesign
        | Reason::NeedsTriage
        | Reason::Closed
        | Reason::LinkedPr
        | Reason::ActiveSession
        | Reason::WaitDependency
        | Reason::DependencyConfirmation
        | Reason::RunningDependencyConflict
        | Reason::Degraded
        | Reason::Paused
        | Reason::Handled
        | Reason::Ignored
        | Reason::Reserved
        | Reason::Cooldown
        | Reason::Retry
        | Reason::UnresolvedWorkflowStep
        | Reason::WorkflowWait
        | Reason::WorkflowHuman
        | Reason::QuotaUnknown
        | Reason::QuotaExceeded
        | Reason::OutsideWindow
        | Reason::Debounce
        | Reason::HourlyCap
        | Reason::ManualOverflow
        | Reason::ActiveCapacity
        | Reason::OpenTaskCapacity
        | Reason::RepositoryCapacity
        | Reason::ProviderCapacity
        | Reason::ProviderOutage
        | Reason::PassCapacity => item.reason.as_str().to_owned(),
    }
}

fn non_launching_explanation<P>(item: &PlannedItem<P>, snapshot: &PlanSnapshot<P>) -> String {
    let (prefix, label, fallback) = if item.reason == Reason::WorkflowHuman {
        ("HUMAN", "human", "HUMAN WORKFLOW_HUMAN")
    } else {
        ("WAIT", "wait", "WAIT WORKFLOW_WAIT")
    };
    snapshot
        .non_launching_steps
        .get(&item.candidate.id)
        .map_or_else(
            || fallback.to_owned(),
            |step| {
                format!(
                    "{prefix} workflow step {}.{} ({label})",
                    step.workflow, step.step
                )
            },
        )
}

fn retry_explanation<P>(item: &PlannedItem<P>, state: &PlanState) -> String {
    if let Some(until) = state.retry_after.get(&item.candidate.id)
        && item.next_retry_at.as_ref() == Some(until)
    {
        return format!(
            "WAIT RETRY (previous delivery result is uncertain until {until}; inspect session or pull request before relaunch or wait for retry)"
        );
    }
    item.next_retry_at.as_ref().map_or_else(
        || "WAIT RETRY".to_owned(),
        |until| format!("WAIT RETRY (next retry {until})"),
    )
}

fn provider_outage_explanation<P>(
    item: &PlannedItem<P>,
    state: &PlanState,
    capacity: &Capacity,
) -> String {
    let Some(pool) = item.provider_pool.as_deref() else {
        return "WAIT PROVIDER_OUTAGE".to_owned();
    };
    let circuit = state.provider_circuits.get(pool);
    if let Some(next_retry) = &item.next_retry_at {
        let cause = circuit
            .and_then(|entry| entry.last_failure_class)
            .map_or("provider_outage", |class| class.as_str());
        return format!("WAIT PROVIDER_OUTAGE (pool {pool}: {cause}; next retry {next_retry})");
    }
    if let Some(work) = circuit
        .filter(|entry| entry.status == CircuitStatus::HalfOpen)
        .and_then(|entry| entry.probe_work_id.as_deref())
    {
        return format!("WAIT PROVIDER_OUTAGE (pool {pool}: recovery probe in flight for {work})");
    }
    if capacity.probe_selected.contains(pool) {
        return format!("WAIT PROVIDER_OUTAGE (pool {pool}: recovery probe already selected)");
    }
    format!("WAIT PROVIDER_OUTAGE (pool {pool})")
}

impl<P> PlannedItem<P> {
    #[must_use]
    pub const fn excluded(&self) -> bool {
        matches!(
            self.reason,
            Reason::Observe
                | Reason::NotAssigned
                | Reason::AssignedElsewhere
                | Reason::ReviewYielded
                | Reason::NoAgent
                | Reason::Closed
                | Reason::LinkedPr
                | Reason::UnresolvedWorkflowStep
                | Reason::Handled
                | Reason::Ignored
        )
    }
}
