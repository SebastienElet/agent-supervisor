use std::collections::BTreeMap;

use agent_supervisor_domain::{DependencyResolution, EventId, Timestamp};
use agent_supervisor_planning::{CandidateKind, Reason};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::store::{DecisionId, DecisionRecord, DecisionStatus, MachineState};

use crate::{
    plan::PlanPolicy,
    run::{
        KIND_POST_MERGE_VALIDATION, KIND_TICKET_COMMENT, KIND_TICKET_UPDATE, RunError,
        evaluate::KIND_ISSUE_START, mark_decisions_obsolete,
    },
};

use super::decision_candidate;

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
