use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_config::Action;
use agent_supervisor_domain::{AdapterResult, DependencyResolution, EventId, Timestamp};
use agent_supervisor_planning::{
    CandidateKind, NonLaunchingAction, NonLaunchingStep, Readiness, Reason,
};
use agent_supervisor_process::{herdr::HerdrSnapshot, route::RouteDecision};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, MachineState, StatePaths,
};

use crate::{
    plan::{PlanPolicy, PlanSnapshot},
    run::{
        KIND_TICKET_COMMENT, KIND_TICKET_UPDATE, RunError, evaluate::KIND_ISSUE_START,
        mark_decisions_obsolete,
    },
};

use super::{decision_candidate, resolve_profile_route};

pub(super) fn resolve_candidate_workflows(
    snapshot: &mut PlanSnapshot,
    state: &MachineState,
    route: &RouteDecision,
    policy: &PlanPolicy,
) {
    let mut pending_comment_work = BTreeSet::new();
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
        candidate.available &= crate::run::dispatch::planning_allows_pr(
            &resolution.resolved,
            candidate.kind,
            decision,
            state,
        );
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
    for candidate in &mut snapshot.candidates {
        if candidate.is_ticket_start() && pending_comment_work.contains(&candidate.work_id) {
            candidate.readiness = Readiness::Blocked;
        }
    }
}

fn unresolved_resume_workflow_event(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> Option<&'static str> {
    if decision.has_unverified_direct_submission() {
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
            if let Some(event) = unresolved_resume_workflow_event(decision, state, herdr, policy) {
                return Some((
                    decision.id().clone(),
                    format!("No configured workflow step for `{event}`"),
                ));
            }
            if !(matches!(
                decision.kind().as_str(),
                KIND_ISSUE_START | KIND_TICKET_UPDATE | KIND_TICKET_COMMENT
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
    mark_decisions_obsolete(state, now, obsolete)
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
