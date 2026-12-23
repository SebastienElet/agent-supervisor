use super::{
    Candidate, CandidateKind, DependencyResolution, PlanPolicy, PlanSnapshot, PlanState, Reason,
    RepositoryPolicy,
    capacity::{Capacity, repo_cap},
};
use crate::wakeup::WakeupGate;
use agent_supervisor_domain::Timestamp;

#[must_use]
pub fn eligibility(candidate: &Candidate, policy: &PlanPolicy) -> Option<Reason> {
    let Some(repository) = &candidate.repository else {
        return Some(Reason::NeedsTriage);
    };
    let Some(rule) = policy.repositories.get(repository) else {
        return Some(Reason::Observe);
    };
    if rule.policy == RepositoryPolicy::Observe {
        return Some(Reason::Observe);
    }
    if !candidate.available {
        return Some(Reason::Degraded);
    }
    if candidate
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case("no-agent"))
    {
        return Some(Reason::NoAgent);
    }
    if candidate
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case("needs-design"))
    {
        return Some(Reason::NeedsDesign);
    }
    if !candidate.open {
        return Some(Reason::Closed);
    }
    if !candidate.metadata_complete {
        return Some(Reason::NeedsTriage);
    }
    if candidate.issue {
        let Some(user) = rule.user.as_ref().filter(|user| !user.trim().is_empty()) else {
            return Some(Reason::NotAssigned);
        };
        if candidate
            .assignees
            .iter()
            .any(|assignee| !assignee.eq_ignore_ascii_case(user))
        {
            return Some(Reason::AssignedElsewhere);
        }
        let assigned = candidate
            .assignees
            .iter()
            .any(|assignee| assignee.eq_ignore_ascii_case(user));
        let authored = candidate
            .author
            .as_ref()
            .is_some_and(|author| author.eq_ignore_ascii_case(user));
        if !(assigned || rule.policy == RepositoryPolicy::Trusted && authored) {
            return Some(Reason::NotAssigned);
        }
        if candidate.is_ticket_start() && candidate.linked_pr {
            return Some(Reason::LinkedPr);
        }
    }
    None
}

pub fn candidate_reason<P>(
    candidate: &Candidate,
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy,
    state: &PlanState,
    now: &Timestamp,
    gate: &WakeupGate,
    capacity: &Capacity,
) -> Reason {
    let unresolved = candidate
        .dependencies
        .iter()
        .any(|dep| dep.resolution != DependencyResolution::Completed);
    if candidate.active_session && unresolved {
        return Reason::RunningDependencyConflict;
    }
    if let Some(reason) = eligibility(candidate, policy) {
        return reason;
    }
    if candidate
        .dependencies
        .iter()
        .any(|dep| dep.resolution == DependencyResolution::Open)
    {
        return Reason::DependencyOpen;
    }
    if unresolved {
        return Reason::DependencyConfirmation;
    }
    match candidate.readiness {
        super::Readiness::WaitingForCi => return Reason::WaitingForCi,
        super::Readiness::Blocked => return Reason::Blocked,
        super::Readiness::Ready => {}
    }
    if candidate.kind == CandidateKind::Review
        && !matches!(
            candidate.trigger,
            super::StepTrigger::ReviewRequested { .. }
        )
    {
        return Reason::ReviewNotRequested;
    }
    if candidate.active_session {
        return Reason::ActiveSession;
    }
    let Some(repository) = &candidate.repository else {
        return Reason::NeedsTriage;
    };
    if state.paused_repositories.contains(repository) {
        return Reason::Paused;
    }
    if state.ignored_work.contains(&candidate.work_id) {
        return Reason::Ignored;
    }
    if state.handled_events.contains(&candidate.id) {
        return Reason::Handled;
    }
    if state
        .cooldowns
        .get(&candidate.work_id)
        .is_some_and(|until| until > now)
    {
        return Reason::Cooldown;
    }
    if state
        .retry_after
        .get(&candidate.work_id)
        .into_iter()
        .chain(state.retry_after.get(&candidate.id))
        .any(|until| until > now)
    {
        return Reason::Retry;
    }
    if candidate.kind == CandidateKind::Cleanup {
        return Reason::Selected;
    }
    if snapshot
        .unresolved_workflow_events
        .contains_key(&candidate.id)
    {
        return Reason::UnresolvedWorkflowStep;
    }
    if let Some(reason) = guard_reason(candidate, snapshot, gate) {
        return reason;
    }
    if capacity.manual_overflow {
        return Reason::ManualOverflow;
    }
    capacity_reason(candidate, repository, policy, capacity)
}

fn capacity_reason(
    candidate: &Candidate,
    repository: &agent_supervisor_domain::RepositoryId,
    policy: &PlanPolicy,
    capacity: &Capacity,
) -> Reason {
    let owns_slot = !candidate.is_ticket_start()
        && capacity
            .per_work
            .get(&candidate.work_id)
            .copied()
            .unwrap_or_default()
            > 0;
    if !owns_slot && capacity.active >= policy.caps.active_agents {
        return Reason::ActiveCapacity;
    }
    if !owns_slot
        && capacity
            .per_repo
            .get(repository)
            .copied()
            .unwrap_or_default()
            >= repo_cap(policy, repository)
    {
        return Reason::RepositoryCapacity;
    }
    if !capacity.tasks.contains(&candidate.work_id)
        && capacity.tasks.len() >= policy.caps.open_tasks
    {
        return Reason::OpenTaskCapacity;
    }
    if !capacity.launches.contains(&candidate.work_id)
        && capacity.launches.len() >= policy.caps.new_starts_per_pass
    {
        return Reason::PassCapacity;
    }
    Reason::Selected
}

fn guard_reason<P>(
    candidate: &Candidate,
    snapshot: &PlanSnapshot<P>,
    gate: &WakeupGate,
) -> Option<Reason> {
    let quota = snapshot
        .profile_routes
        .get(&candidate.id)
        .map_or(snapshot.quota_used_percent, |route| {
            route.quota_used_percent
        });
    match quota {
        Some(used) if used.is_finite() && (0.0..85.0).contains(&used) => {}
        Some(used) if used.is_finite() && (85.0..=100.0).contains(&used) => {
            return Some(Reason::QuotaExceeded);
        }
        _ => return Some(Reason::QuotaUnknown),
    }
    if let WakeupGate::Defer(deferral) = gate {
        return Some(match deferral.reason {
            crate::wakeup::WakeupBlockReason::OutsideWindow => Reason::OutsideWindow,
            crate::wakeup::WakeupBlockReason::Debounce => Reason::Debounce,
            crate::wakeup::WakeupBlockReason::HourlyCap => Reason::HourlyCap,
        });
    }
    None
}
