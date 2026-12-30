use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_config::Action;
use agent_supervisor_domain::{AdapterId, AdapterResult, DependencyResolution, EventId, Timestamp};
use agent_supervisor_planning::{
    CandidateKind, HandledGuard, NonLaunchingAction, NonLaunchingStep, Readiness, Reason,
    record_handled_guard,
};
use agent_supervisor_process::{herdr::HerdrSnapshot, route::RouteDecision};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, MachineState, StatePaths,
};

use crate::{
    plan::{Plan, PlanPolicy, PlanSnapshot, plan_with_guards},
    run::{
        DegradedScopes, KIND_FINISHED_WITHOUT_PR, KIND_POST_MERGE_VALIDATION, KIND_TICKET_COMMENT,
        KIND_TICKET_UPDATE, RunError, evaluate::KIND_ISSUE_START, mark_decisions_obsolete,
    },
};

use super::{decision_candidate, resolve_profile_route, resolved_snapshot};

pub(in crate::run) fn evaluate(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    route: &RouteDecision,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    now: &Timestamp,
    paths: &StatePaths,
) -> Result<Plan, RunError> {
    let snapshot = resolved_snapshot(state, herdr, route, refreshed, policy);
    evaluate_snapshot(state, herdr, policy, now, paths, &snapshot)
}

pub(crate) fn record_state_handled_guards(
    state: &MachineState,
    policy: &PlanPolicy,
    handled_events: &mut BTreeSet<String>,
    handled_guards: &mut BTreeMap<String, HandledGuard>,
) {
    for key in &state.planning().handled_events {
        record_handled_guard(handled_guards, key.clone(), HandledGuard::PersistedEvent);
    }
    for ticket in state.adapters().values().flat_map(AdapterResult::tickets) {
        let event = ticket.event_id();
        let issue_key = format!("issue:{}", ticket.key());
        if state.decisions().iter().any(|decision| {
            decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR
                && decision.status().is_active()
                && decision.event_ids().contains(&event)
        }) {
            handled_events.insert(issue_key.clone());
            record_handled_guard(handled_guards, issue_key, HandledGuard::FinishedWithoutPr);
        } else if crate::run::personal::has_handled_ticket_revision(
            state,
            std::slice::from_ref(&event),
        ) {
            let guard =
                if crate::run::pr_links::work_is_published(state, ticket.key().as_str(), policy) {
                    HandledGuard::MergedPr
                } else {
                    HandledGuard::PersistedEvent
                };
            handled_events.insert(issue_key.clone());
            record_handled_guard(handled_guards, issue_key, guard);
        } else if crate::run::personal::handled_post_merge_validation(state, ticket.key().as_str())
        {
            handled_events.insert(issue_key.clone());
            record_handled_guard(handled_guards, issue_key, HandledGuard::PostMergeValidation);
        }
    }
}

pub(in crate::run) fn evaluate_snapshot(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    now: &Timestamp,
    _paths: &StatePaths,
    snapshot: &PlanSnapshot,
) -> Result<Plan, RunError> {
    let mut planning = state.planning().clone();
    let mut handled_guards = BTreeMap::new();
    record_state_handled_guards(
        state,
        policy,
        &mut planning.handled_events,
        &mut handled_guards,
    );
    planning.wakeups = crate::run::extract_wakeup_timestamps(state)?;
    for decision in state.decisions() {
        let Some(candidate) = decision_candidate(decision, state, herdr) else {
            continue;
        };
        if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR && decision.status().is_active() {
            let matches_current_ticket = decision.event_ids().iter().all(|event| {
                let Some((tracker, ticket_id)) = event.ticket() else {
                    return true;
                };
                agent_supervisor_domain::find_ticket(state.adapters(), tracker, ticket_id)
                    .is_none_or(|ticket| ticket.event_id() == *event)
            });
            if matches_current_ticket {
                let key = format!("issue:{}", candidate.work_id);
                planning.handled_events.insert(key.clone());
                record_handled_guard(&mut handled_guards, key, HandledGuard::FinishedWithoutPr);
                planning.handled_events.insert(decision.id().to_string());
                record_handled_guard(
                    &mut handled_guards,
                    decision.id().to_string(),
                    HandledGuard::FinishedWithoutPr,
                );
            }
            continue;
        }
        if let Some(guard) = match decision.status() {
            DecisionStatus::AwaitingHuman => Some(HandledGuard::AwaitingHuman),
            DecisionStatus::Claimed => Some(HandledGuard::DecisionClaimed),
            DecisionStatus::Sent => Some(HandledGuard::DecisionSent),
            DecisionStatus::Pending | DecisionStatus::Handled | DecisionStatus::Obsolete => None,
        } {
            let key = format!("issue:{}", candidate.work_id);
            planning.handled_events.insert(key.clone());
            record_handled_guard(&mut handled_guards, key, guard);
        } else if decision.status() == DecisionStatus::Pending
            && matches!(
                decision.kind().as_str(),
                KIND_ISSUE_START | KIND_TICKET_UPDATE
            )
            && crate::run::personal::has_handled_ticket_revision(state, decision.event_ids())
        {
            let guard =
                if crate::run::pr_links::work_is_published(state, &candidate.work_id, policy) {
                    HandledGuard::MergedPr
                } else {
                    HandledGuard::PersistedEvent
                };
            let key = decision.id().to_string();
            planning.handled_events.insert(key.clone());
            record_handled_guard(&mut handled_guards, key, guard);
        }
    }
    plan_with_guards(snapshot, policy, &planning, &handled_guards, now)
}

pub(super) fn resolve_candidate_workflows(
    snapshot: &mut PlanSnapshot,
    state: &MachineState,
    route: &RouteDecision,
    policy: &PlanPolicy,
) {
    let mut pending_comment_work = BTreeSet::new();
    let mut excluded_candidates = BTreeSet::new();
    for candidate in &mut snapshot.candidates {
        if candidate.kind == CandidateKind::Cleanup {
            continue;
        }
        let Some(resolution) = policy
            .candidate_repository(candidate)
            .and_then(|repo| policy.workflow_resolutions.get(repo))
        else {
            continue;
        };
        let decision = state
            .decisions()
            .iter()
            .find(|decision| decision.id().as_str() == candidate.id);
        match crate::run::dispatch::planning_pr_scope(
            &resolution.resolved,
            candidate.kind,
            Some(&candidate.id),
            decision,
            state,
        ) {
            crate::run::dispatch::PrScopeOutcome::Allowed => {}
            crate::run::dispatch::PrScopeOutcome::ExcludedByPolicy(_) => {
                excluded_candidates.insert(candidate.id.clone());
                continue;
            }
            crate::run::dispatch::PrScopeOutcome::Unavailable => {
                candidate.available = false;
            }
        }
        match crate::run::dispatch::resolved_step_for_candidate(
            resolution, candidate, decision, state,
        ) {
            Ok(resolved) => {
                if candidate.kind == CandidateKind::Resume
                    && decision
                        .is_some_and(|decision| decision.kind().as_str() == KIND_TICKET_COMMENT)
                {
                    pending_comment_work.insert(candidate.work_id.clone());
                }
                candidate.step_score = Some(resolved.priority);
                match resolved.action {
                    Some(Action::Wait) => {
                        snapshot.non_launching_steps.insert(
                            candidate.id.clone(),
                            NonLaunchingStep {
                                action: NonLaunchingAction::Wait,
                                workflow: resolved.workflow,
                                step: resolved.step,
                            },
                        );
                    }
                    Some(Action::Human) => {
                        snapshot.non_launching_steps.insert(
                            candidate.id.clone(),
                            NonLaunchingStep {
                                action: NonLaunchingAction::Human,
                                workflow: resolved.workflow,
                                step: resolved.step,
                            },
                        );
                    }
                    Some(Action::Agent) | None => {
                        if let Some(selection) = resolved.profile_selection {
                            snapshot.profile_routes.insert(
                                candidate.id.clone(),
                                resolve_profile_route(route, selection, policy),
                            );
                        }
                    }
                }
            }
            Err(event) => {
                snapshot
                    .unresolved_workflow_events
                    .insert(candidate.id.clone(), event.to_owned());
            }
        }
    }
    if !excluded_candidates.is_empty() {
        snapshot
            .candidates
            .retain(|candidate| !excluded_candidates.contains(&candidate.id));
        snapshot
            .review_yield_details
            .retain(|id, _| !excluded_candidates.contains(id));
    }
    for candidate in &mut snapshot.candidates {
        if candidate.is_ticket_start() && pending_comment_work.contains(&candidate.work_id) {
            candidate.readiness = Readiness::Blocked;
        }
    }
}

fn excluded_pr_policy_reason(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> Option<&'static str> {
    let candidate = decision_candidate(decision, state, herdr)?;
    if !matches!(candidate.kind, CandidateKind::Review | CandidateKind::CiFix) {
        return None;
    }
    let resolution = policy
        .candidate_repository(&candidate)
        .and_then(|repo| policy.workflow_resolutions.get(repo))?;
    match crate::run::dispatch::planning_pr_scope(
        &resolution.resolved,
        candidate.kind,
        Some(&candidate.id),
        Some(decision),
        state,
    ) {
        crate::run::dispatch::PrScopeOutcome::ExcludedByPolicy(reason) => Some(reason),
        crate::run::dispatch::PrScopeOutcome::Allowed
        | crate::run::dispatch::PrScopeOutcome::Unavailable => None,
    }
}

fn unresolved_resume_workflow_event(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> Option<&'static str> {
    if decision.has_unverified_direct_submission()
        || decision.kind().as_str() == KIND_POST_MERGE_VALIDATION
    {
        return None;
    }
    let candidate = decision_candidate(decision, state, herdr)?;
    if candidate.kind != CandidateKind::Resume {
        return None;
    }
    let resolution = policy
        .candidate_repository(&candidate)
        .and_then(|repo| policy.workflow_resolutions.get(repo))?;
    crate::run::dispatch::resolved_step_for_candidate(resolution, &candidate, Some(decision), state)
        .err()
}

pub(in crate::run) fn filter_resolved_candidates(
    candidates: Vec<DecisionRecord>,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    event_reasons: &mut BTreeMap<EventId, String>,
) -> Vec<DecisionRecord> {
    let mut kept = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if candidate.kind().as_str() == KIND_TICKET_UPDATE
            && crate::run::personal::has_handled_ticket_revision(state, candidate.event_ids())
        {
            for event_id in candidate.event_ids() {
                event_reasons.insert(
                    event_id.clone(),
                    "Ticket revision already handled".to_owned(),
                );
            }
            continue;
        }
        if candidate.kind().as_str() == KIND_TICKET_UPDATE
            && crate::run::personal::decision_matches_post_merge_request(&candidate, state, policy)
        {
            for event_id in candidate.event_ids() {
                event_reasons.insert(
                    event_id.clone(),
                    "Explicit post-merge validation request supersedes ordinary ticket update"
                        .to_owned(),
                );
            }
            continue;
        }
        if let Some(reason) = excluded_pr_policy_reason(&candidate, state, herdr, policy) {
            for event_id in candidate.event_ids() {
                event_reasons.insert(event_id.clone(), reason.to_owned());
            }
            continue;
        }
        if let Some(event) = unresolved_resume_workflow_event(&candidate, state, herdr, policy) {
            let reason = format!("No configured workflow step for `{event}`");
            for event_id in candidate.event_ids() {
                event_reasons.insert(event_id.clone(), reason.clone());
            }
            continue;
        }
        kept.push(candidate);
    }
    kept
}

pub(in crate::run) fn discard_ineligible_pending(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let obsolete: Vec<(DecisionId, String)> = state
        .decisions()
        .iter()
        .filter(|decision| decision.status() == DecisionStatus::Pending)
        .filter_map(|decision| {
            if let Some(reason) = excluded_pr_policy_reason(decision, state, herdr, policy) {
                return Some((decision.id().clone(), reason.to_owned()));
            }
            if let Some(event) = unresolved_resume_workflow_event(decision, state, herdr, policy) {
                return Some((
                    decision.id().clone(),
                    format!("No configured workflow step for `{event}`"),
                ));
            }
            if decision.kind().as_str() == KIND_TICKET_UPDATE
                && !decision.has_unverified_direct_submission()
                && crate::run::personal::has_handled_ticket_revision(state, decision.event_ids())
            {
                return Some((
                    decision.id().clone(),
                    "Ticket revision already handled".to_owned(),
                ));
            }
            if matches!(
                decision.kind().as_str(),
                KIND_ISSUE_START | KIND_TICKET_UPDATE
            ) && crate::run::personal::decision_matches_post_merge_request(
                decision, state, policy,
            ) {
                return Some((
                    decision.id().clone(),
                    "Superseded by explicit post-merge validation request".to_owned(),
                ));
            }
            if decision.kind().as_str() == KIND_POST_MERGE_VALIDATION
                && !crate::run::personal::decision_matches_post_merge_request(
                    decision, state, policy,
                )
            {
                return Some((
                    decision.id().clone(),
                    "Post-merge validation request is no longer active".to_owned(),
                ));
            }
            if !(matches!(
                decision.kind().as_str(),
                KIND_ISSUE_START
                    | KIND_TICKET_UPDATE
                    | KIND_TICKET_COMMENT
                    | KIND_POST_MERGE_VALIDATION
            ) || decision.id().as_str().starts_with("relaunch-"))
            {
                return None;
            }
            let mut candidate = decision_candidate(decision, state, herdr)?;
            if candidate.repository.is_none() {
                candidate.repository = policy.candidate_repository(&candidate).cloned();
            }
            if candidate
                .dependencies
                .iter()
                .any(|dependency| dependency.resolution != DependencyResolution::Completed)
            {
                return Some((
                    decision.id().clone(),
                    format!("Planning eligibility changed: {:?}", Reason::WaitDependency),
                ));
            }
            let reason = crate::plan::eligibility(&candidate, policy)?;
            matches!(
                reason,
                Reason::NotAssigned
                    | Reason::AssignedElsewhere
                    | Reason::NoAgent
                    | Reason::Closed
                    | Reason::LinkedPr
            )
            .then(|| {
                (
                    decision.id().clone(),
                    format!("Planning eligibility changed: {reason:?}"),
                )
            })
        })
        .collect();
    let obsoleted = mark_decisions_obsolete(state, now, obsolete)?;
    for id in &obsoleted {
        crate::run::personal::reset_prelaunch_obsolete(state, id);
    }
    Ok(obsoleted)
}

pub(in crate::run) fn refresh_ignored(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    paths: &StatePaths,
) -> Result<(), RunError> {
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let mut work = BTreeSet::new();
    for ticket in state.adapters().values().flat_map(AdapterResult::tickets) {
        if ignored.contains(&crate::control::work_key(&ticket.event_id())) {
            work.insert(ticket.key().to_string());
        }
    }
    for decision in state.decisions().iter().chain(state.history()) {
        if decision
            .event_ids()
            .iter()
            .any(|event| ignored.contains(&crate::control::work_key(event)))
            && let Some(candidate) = decision_candidate(decision, state, herdr)
        {
            work.insert(candidate.work_id);
        }
    }
    state.planning_mut().ignored_work = work;
    Ok(())
}
