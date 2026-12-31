use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{AdapterId, EventId, ExternalId, PullRequestState};
use agent_supervisor_planning::{
    Candidate, CandidateKind, ForgeRequest, Priority, Readiness, StepTrigger,
};
use agent_supervisor_store::store::{DecisionStatus, MachineState};

use crate::{
    plan::PlanPolicy,
    run::{DegradedScopes, planning},
};

use super::{
    ReviewYieldEvaluation, evaluate_pull_request, evaluate_pull_request_with_recovery,
    is_review_overlap_wait,
};

pub(in crate::run) fn annotate_planning_reviews(
    state: &MachineState,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    candidates: &mut Vec<Candidate>,
    review_yield_details: &mut BTreeMap<String, String>,
) {
    let mut represented_heads =
        annotate_existing_reviews(state, refreshed, policy, candidates, review_yield_details);
    add_incomplete_review_candidates(
        state,
        refreshed,
        policy,
        candidates,
        review_yield_details,
        &mut represented_heads,
    );
}

fn annotate_existing_reviews(
    state: &MachineState,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    candidates: &mut [Candidate],
    review_yield_details: &mut BTreeMap<String, String>,
) -> BTreeSet<EventId> {
    let mut represented_heads = BTreeSet::new();
    for candidate in candidates.iter_mut() {
        if candidate.kind != CandidateKind::Review {
            continue;
        }
        let Some(decision) = state
            .decisions()
            .iter()
            .find(|decision| decision.id().as_str() == candidate.id)
        else {
            continue;
        };
        if let Some(event @ EventId::PullRequestHead { .. }) = decision.event_ids().first() {
            represented_heads.insert(event.clone());
        }
        if is_review_overlap_wait(decision) {
            candidate.readiness = Readiness::ReviewOverlap;
            candidate.available = true;
            if let Some(reason) = decision
                .transitions()
                .last()
                .and_then(|transition| transition.reason())
            {
                review_yield_details.insert(candidate.id.clone(), reason.as_str().to_owned());
            }
            continue;
        }
        if decision.status() != DecisionStatus::Pending {
            continue;
        }
        let Some(pr) = crate::run::dispatch::ci::decision_pull_request(decision, state) else {
            continue;
        };
        let pr_degraded = state.adapters().values().any(|adapter| {
            adapter.adapter().supports_forge(pr.forge())
                && refreshed
                    .get(&adapter.adapter())
                    .is_none_or(|scope| scope.covers_pr(&pr.key()))
        });
        if pr_degraded {
            continue;
        }
        let allow_approved_unassigned =
            crate::run::dispatch::is_merge_queue_recovery_decision(decision);
        match evaluate_pull_request_with_recovery(pr, policy, allow_approved_unassigned) {
            ReviewYieldEvaluation::YieldToOthers {
                other_reviewers, ..
            } => {
                candidate.readiness = Readiness::ReviewYielded;
                candidate.available = true;
                review_yield_details.insert(
                    candidate.id.clone(),
                    format!("other assigned reviewer(s): {}", other_reviewers.join(", ")),
                );
            }
            ReviewYieldEvaluation::Incomplete => {
                candidate.readiness = Readiness::ReviewersIncomplete;
                candidate.available = true;
                review_yield_details.insert(
                    candidate.id.clone(),
                    "reviewer assignments incomplete; waiting to verify".to_owned(),
                );
            }
            ReviewYieldEvaluation::Disabled
            | ReviewYieldEvaluation::NotAssigned
            | ReviewYieldEvaluation::SoleReviewer => {}
        }
    }
    represented_heads
}

fn add_incomplete_review_candidates(
    state: &MachineState,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    candidates: &mut Vec<Candidate>,
    review_yield_details: &mut BTreeMap<String, String>,
    represented_heads: &mut BTreeSet<EventId>,
) {
    for adapter in state.adapters().values() {
        let Some(degraded) = refreshed.get(&adapter.adapter()) else {
            continue;
        };
        for pr in adapter.pull_requests() {
            if pr.state() != PullRequestState::Open
                || pr.is_draft()
                || degraded.covers_pr(&pr.key())
                || policy.review_yield(pr.repository()).is_disabled()
                || policy.requested_reviewer(pr.repository()).is_none()
                || policy
                    .workflow_resolutions
                    .get(pr.repository())
                    .is_some_and(|resolution| {
                        matches!(
                            crate::run::dispatch::target_scope(
                                &resolution.resolved,
                                CandidateKind::Review,
                                pr.destination_branch()
                                    .map(agent_supervisor_domain::NonEmptyText::as_str),
                                Some(pr.author().as_str()),
                            ),
                            crate::run::dispatch::PrScopeOutcome::ExcludedByPolicy(_)
                        )
                    })
            {
                continue;
            }
            let head_event = pr.head_event_id();
            if represented_heads.contains(&head_event) {
                continue;
            }
            if evaluate_pull_request(pr, policy) != ReviewYieldEvaluation::Incomplete {
                continue;
            }
            let Ok(number_id) = ExternalId::parse(pr.number().to_string()) else {
                continue;
            };
            let id = format!("review-incomplete:{}", pr.key());
            review_yield_details.insert(
                id.clone(),
                "reviewer assignments incomplete; waiting to verify".to_owned(),
            );
            candidates.push(Candidate {
                id,
                work_id: planning::pr_work_id(&pr.key().to_string(), state),
                repository: Some(pr.repository().clone()),
                human_request: None,
                trigger: StepTrigger::ReviewRequested {
                    request: ForgeRequest {
                        forge: pr.forge(),
                        id: number_id,
                    },
                },
                readiness: Readiness::ReviewersIncomplete,
                step_score: None,
                kind: CandidateKind::Review,
                issue: false,
                resume_authorized: false,
                priority: Priority::P2,
                queued_at: pr.updated_at().clone(),
                author: None,
                assignees: Vec::new(),
                labels: Vec::new(),
                open: true,
                linked_pr: true,
                active_session: false,
                metadata_complete: true,
                dependencies: Vec::new(),
                available: true,
            });
            represented_heads.insert(head_event);
        }
    }
}
