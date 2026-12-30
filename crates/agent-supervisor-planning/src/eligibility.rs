use super::{
    Candidate, CandidateKind, DependencyResolution, HandledGuard, PlanPolicy, PlanSnapshot,
    PlanState, Readiness, Reason, RepositoryPolicy, RepositoryRule, StepTrigger,
    capacity::{Capacity, repo_cap},
    provider::ProviderEvaluation,
};
use crate::wakeup::WakeupGate;
use agent_supervisor_domain::Timestamp;

fn first_reason(rules: &[(bool, Reason)]) -> Option<Reason> {
    rules
        .iter()
        .find_map(|&(matched, reason)| matched.then_some(reason))
}

#[must_use]
pub fn eligibility(candidate: &Candidate, policy: &PlanPolicy) -> Option<Reason> {
    let Some(repository) = &candidate.repository else {
        return Some(Reason::NeedsTriage);
    };
    let Some(rule) = policy.repositories.get(repository) else {
        return Some(Reason::Observe);
    };
    let has_label = |target: &str| {
        candidate
            .labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case(target))
    };
    if let Some(reason) = first_reason(&[
        (rule.policy == RepositoryPolicy::Observe, Reason::Observe),
        (has_label("no-agent"), Reason::NoAgent),
        (has_label("needs-design"), Reason::NeedsDesign),
        (!candidate.open, Reason::Closed),
        (!candidate.metadata_complete, Reason::NeedsTriage),
    ]) {
        return Some(reason);
    }
    if candidate.issue
        && let Some(reason) = issue_eligibility(candidate, rule)
    {
        return Some(reason);
    }
    (!candidate.available).then_some(Reason::Degraded)
}

fn issue_eligibility(candidate: &Candidate, rule: &RepositoryRule) -> Option<Reason> {
    let Some(user) = rule.user.as_ref().filter(|user| !user.trim().is_empty()) else {
        return Some(Reason::NotAssigned);
    };
    let assigned_elsewhere = candidate
        .assignees
        .iter()
        .any(|assignee| !assignee.eq_ignore_ascii_case(user));
    let assigned = candidate
        .assignees
        .iter()
        .any(|assignee| assignee.eq_ignore_ascii_case(user));
    let authored = candidate
        .author
        .as_ref()
        .is_some_and(|author| author.eq_ignore_ascii_case(user));
    let permitted = assigned || (rule.policy == RepositoryPolicy::Trusted && authored);
    first_reason(&[
        (assigned_elsewhere, Reason::AssignedElsewhere),
        (!permitted, Reason::NotAssigned),
        (candidate.linked_pr, Reason::LinkedPr),
    ])
}

fn event_handled_guard(candidate: &Candidate, state: &PlanState) -> HandledGuard {
    state
        .handled_guards
        .get(&candidate.id)
        .copied()
        .unwrap_or(HandledGuard::PersistedEvent)
}

fn pre_provider_handled(
    candidate: &Candidate,
    state: &PlanState,
    event_guard: HandledGuard,
) -> Option<(Reason, Option<HandledGuard>)> {
    if event_guard == HandledGuard::FinishedWithoutPr
        && state.handled_events.contains(&candidate.id)
    {
        return Some((Reason::Handled, Some(HandledGuard::FinishedWithoutPr)));
    }
    if candidate.is_ticket_start() && state.closed_ticket_starts.contains(&candidate.work_id) {
        let guard = state
            .closed_ticket_guards
            .get(&candidate.work_id)
            .copied()
            .unwrap_or(HandledGuard::CleanupClosed);
        return Some((Reason::Handled, Some(guard)));
    }
    None
}

pub(crate) fn pre_provider_reason<P>(
    candidate: &Candidate,
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy,
    state: &PlanState,
    now: &Timestamp,
) -> Option<(Reason, Option<HandledGuard>)> {
    let event_guard = event_handled_guard(candidate, state);
    if let Some(handled) = pre_provider_handled(candidate, state, event_guard) {
        return Some(handled);
    }
    let unresolved = candidate
        .dependencies
        .iter()
        .any(|dep| dep.resolution != DependencyResolution::Completed);
    if candidate.active_session && unresolved {
        return Some((Reason::RunningDependencyConflict, None));
    }
    if let Some(reason) = eligibility(candidate, policy) {
        let resolved = if reason == Reason::Degraded {
            first_reason(&[
                (
                    state.ignored_work.contains(&candidate.work_id),
                    Reason::Ignored,
                ),
                (
                    state.handled_events.contains(&candidate.id),
                    Reason::Handled,
                ),
            ])
            .unwrap_or(reason)
        } else {
            reason
        };
        let guard = (resolved == Reason::Handled).then_some(event_guard);
        return Some((resolved, guard));
    }
    let has_open_dep = candidate
        .dependencies
        .iter()
        .any(|dep| dep.resolution == DependencyResolution::Open);
    if let Some(reason) = first_reason(&[
        (has_open_dep, Reason::WaitDependency),
        (unresolved, Reason::DependencyConfirmation),
    ]) {
        return Some((reason, None));
    }
    if let Some(reason) = readiness_reason(candidate.readiness) {
        return Some((reason, None));
    }
    let review_not_requested = candidate.kind == CandidateKind::Review
        && !matches!(candidate.trigger, StepTrigger::ReviewRequested { .. });
    if let Some(reason) = first_reason(&[
        (review_not_requested, Reason::ReviewNotRequested),
        (candidate.active_session, Reason::ActiveSession),
    ]) {
        return Some((reason, None));
    }
    let Some(repository) = &candidate.repository else {
        return Some((Reason::NeedsTriage, None));
    };
    let in_cooldown = state
        .cooldowns
        .get(&candidate.work_id)
        .is_some_and(|until| until > now);
    let in_retry = state
        .retry_after
        .get(&candidate.work_id)
        .into_iter()
        .chain(state.retry_after.get(&candidate.id))
        .any(|until| until > now);
    if let Some(reason) = first_reason(&[
        (
            state.paused_repositories.contains(repository),
            Reason::Paused,
        ),
        (
            state.ignored_work.contains(&candidate.work_id),
            Reason::Ignored,
        ),
        (
            state.handled_events.contains(&candidate.id),
            Reason::Handled,
        ),
        (in_cooldown, Reason::Cooldown),
        (in_retry, Reason::Retry),
        (candidate.kind == CandidateKind::Cleanup, Reason::Selected),
        (
            snapshot
                .unresolved_workflow_events
                .contains_key(&candidate.id),
            Reason::UnresolvedWorkflowStep,
        ),
    ]) {
        let guard = (reason == Reason::Handled).then_some(event_guard);
        return Some((reason, guard));
    }
    if let Some(step) = snapshot.non_launching_steps.get(&candidate.id) {
        return Some((
            match step.action {
                super::NonLaunchingAction::Wait => Reason::WorkflowWait,
                super::NonLaunchingAction::Human => Reason::WorkflowHuman,
            },
            None,
        ));
    }
    (candidate.readiness == Readiness::DispatchBlocked).then_some((Reason::Blocked, None))
}

const fn readiness_reason(readiness: Readiness) -> Option<Reason> {
    match readiness {
        Readiness::WaitingForCi => Some(Reason::WaitingForCi),
        Readiness::Blocked => Some(Reason::Blocked),
        Readiness::ReviewYielded => Some(Reason::ReviewYielded),
        Readiness::ReviewersIncomplete => Some(Reason::ReviewersIncomplete),
        Readiness::ReviewOverlap => Some(Reason::ReviewOverlap),
        Readiness::ReviewVerdictHuman => Some(Reason::ReviewVerdictHuman),
        Readiness::Ready | Readiness::DispatchBlocked => None,
    }
}

pub(crate) fn post_provider_reason<P>(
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
    let repo_active = capacity
        .per_repo
        .get(repository)
        .copied()
        .unwrap_or_default();
    first_reason(&[
        (
            !owns_slot && capacity.active >= policy.caps.active_agents,
            Reason::ActiveCapacity,
        ),
        (
            !owns_slot && repo_active >= repo_cap(policy, repository),
            Reason::RepositoryCapacity,
        ),
        (
            !capacity.tasks.contains(&candidate.work_id)
                && capacity.tasks.len() >= policy.caps.open_tasks,
            Reason::OpenTaskCapacity,
        ),
        (
            !capacity.launches.contains(&candidate.work_id)
                && capacity.launches.len() >= policy.caps.new_starts_per_pass,
            Reason::PassCapacity,
        ),
    ])
    .unwrap_or(Reason::Selected)
}
