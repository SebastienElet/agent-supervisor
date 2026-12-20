use super::{
    Candidate, CandidateKind, DependencyResolution, PlanPolicy, PlanSnapshot, PlanState, Reason,
    RepositoryPolicy, ReservationDelivery,
    capacity::{Capacity, repo_cap},
};
use crate::run::WakeupGate;
use crate::state::Timestamp;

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
        if candidate.is_ticket_start() && !candidate.structured {
            return Some(Reason::NeedsTriage);
        }
    }
    None
}

pub(super) fn candidate_reason(
    candidate: &Candidate,
    snapshot: &PlanSnapshot,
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
    if state.reservations.values().any(|reservation| {
        reservation.work_id == candidate.work_id
            && (candidate.is_ticket_start()
                || reservation.delivery == ReservationDelivery::Starting
                    && !candidate.resume_authorized)
    }) {
        return Reason::Reserved;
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
        .is_some_and(|until| until > now)
    {
        return Reason::Retry;
    }
    if candidate.kind == CandidateKind::Cleanup {
        return Reason::Selected;
    }
    if let Some(reason) = guard_reason(snapshot, gate) {
        return reason;
    }
    if capacity.manual_overflow {
        return Reason::ManualOverflow;
    }
    capacity_reason(candidate, repository, policy, capacity)
}

fn capacity_reason(
    candidate: &Candidate,
    repository: &crate::state::RepositoryId,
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

fn guard_reason(snapshot: &PlanSnapshot, gate: &WakeupGate) -> Option<Reason> {
    match snapshot.quota_used_percent {
        Some(used) if used.is_finite() && (0.0..85.0).contains(&used) => {}
        Some(used) if used.is_finite() && (85.0..=100.0).contains(&used) => {
            return Some(Reason::QuotaExceeded);
        }
        _ => return Some(Reason::QuotaUnknown),
    }
    if let WakeupGate::Defer(deferral) = gate {
        return Some(match deferral.reason {
            crate::run::WakeupBlockReason::OutsideWindow => Reason::OutsideWindow,
            crate::run::WakeupBlockReason::Debounce => Reason::Debounce,
            crate::run::WakeupBlockReason::HourlyCap => Reason::HourlyCap,
        });
    }
    None
}
