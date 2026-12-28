use super::{
    Candidate, CandidateKind, DependencyResolution, PlanPolicy, PlanSnapshot, PlanState, Reason,
    RepositoryPolicy,
    capacity::{Capacity, repo_cap},
    provider::ProviderEvaluation,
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
        if candidate.linked_pr {
            return Some(Reason::LinkedPr);
        }
    }
    if !candidate.available {
        return Some(Reason::Degraded);
    }
    None
}

pub fn pre_provider_reason<P>(
    candidate: &Candidate,
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy,
    state: &PlanState,
    now: &Timestamp,
) -> Option<Reason> {
    if candidate.is_ticket_start() && state.closed_ticket_starts.contains(&candidate.work_id) {
        return Some(Reason::Handled);
    }
    let unresolved = candidate
        .dependencies
        .iter()
        .any(|dep| dep.resolution != DependencyResolution::Completed);
    if candidate.active_session && unresolved {
        return Some(Reason::RunningDependencyConflict);
    }
    if let Some(reason) = eligibility(candidate, policy) {
        if reason == Reason::Degraded {
            if state.ignored_work.contains(&candidate.work_id) {
                return Some(Reason::Ignored);
            }
            if state.handled_events.contains(&candidate.id) {
                return Some(Reason::Handled);
            }
        }
        return Some(reason);
    }
    if candidate
        .dependencies
        .iter()
        .any(|dep| dep.resolution == DependencyResolution::Open)
    {
        return Some(Reason::WaitDependency);
    }
    if unresolved {
        return Some(Reason::DependencyConfirmation);
    }
    match candidate.readiness {
        super::Readiness::WaitingForCi => return Some(Reason::WaitingForCi),
        super::Readiness::Blocked => return Some(Reason::Blocked),
        super::Readiness::ReviewYielded => return Some(Reason::ReviewYielded),
        super::Readiness::ReviewersIncomplete => return Some(Reason::ReviewersIncomplete),
        super::Readiness::ReviewOverlap => return Some(Reason::ReviewOverlap),
        super::Readiness::ReviewVerdictHuman => return Some(Reason::ReviewVerdictHuman),
        super::Readiness::Ready | super::Readiness::DispatchBlocked => {}
    }
    if candidate.kind == CandidateKind::Review
        && !matches!(
            candidate.trigger,
            super::StepTrigger::ReviewRequested { .. }
        )
    {
        return Some(Reason::ReviewNotRequested);
    }
    if candidate.active_session {
        return Some(Reason::ActiveSession);
    }
    let Some(repository) = &candidate.repository else {
        return Some(Reason::NeedsTriage);
    };
    if state.paused_repositories.contains(repository) {
        return Some(Reason::Paused);
    }
    if state.ignored_work.contains(&candidate.work_id) {
        return Some(Reason::Ignored);
    }
    if state.handled_events.contains(&candidate.id) {
        return Some(Reason::Handled);
    }
    if state
        .cooldowns
        .get(&candidate.work_id)
        .is_some_and(|until| until > now)
    {
        return Some(Reason::Cooldown);
    }
    if state
        .retry_after
        .get(&candidate.work_id)
        .into_iter()
        .chain(state.retry_after.get(&candidate.id))
        .any(|until| until > now)
    {
        return Some(Reason::Retry);
    }
    if candidate.kind == CandidateKind::Cleanup {
        return Some(Reason::Selected);
    }
    if snapshot
        .unresolved_workflow_events
        .contains_key(&candidate.id)
    {
        return Some(Reason::UnresolvedWorkflowStep);
    }
    if let Some(step) = snapshot.non_launching_steps.get(&candidate.id) {
        return Some(match step.action {
            super::NonLaunchingAction::Wait => Reason::WorkflowWait,
            super::NonLaunchingAction::Human => Reason::WorkflowHuman,
        });
    }
    if candidate.readiness == super::Readiness::DispatchBlocked {
        return Some(Reason::Blocked);
    }
    None
}

pub fn post_provider_reason<P>(
    candidate: &Candidate,
    policy: &PlanPolicy,
    gate: &WakeupGate,
    capacity: &Capacity,
    provider: &ProviderEvaluation<P>,
) -> Reason {
    if let Some(reason @ (Reason::QuotaUnknown | Reason::QuotaExceeded | Reason::ProviderOutage)) =
        provider.blocking_reason
    {
        return reason;
    }
    if let WakeupGate::Defer(deferral) = gate {
        return match deferral.reason {
            crate::wakeup::WakeupBlockReason::OutsideWindow => Reason::OutsideWindow,
            crate::wakeup::WakeupBlockReason::Debounce => Reason::Debounce,
            crate::wakeup::WakeupBlockReason::HourlyCap => Reason::HourlyCap,
        };
    }
    if let Some(reason) = provider.blocking_reason {
        return reason;
    }
    let Some(repository) = &candidate.repository else {
        return Reason::NeedsTriage;
    };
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
