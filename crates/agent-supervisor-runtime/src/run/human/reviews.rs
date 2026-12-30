use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, DegradedScopes as DomainDegradedScopes, ErrorCode, EventId,
    POLL_INTERVAL_CODE, PullRequest, PullRequestKey, PullRequestState,
};
use agent_supervisor_store::{
    derive_decision_id,
    store::{DecisionKind, DecisionRecord, DecisionStatus, MachineState},
};

use crate::{
    plan::PlanPolicy,
    run::{DegradedScopes, PassInputs, RunError},
};

use super::text;

pub(crate) const REVIEW_REQUESTED: &str = "review_requested";

pub(crate) fn same_actor(first: &str, second: &str) -> bool {
    first
        .trim_matches(['{', '}'])
        .eq_ignore_ascii_case(second.trim_matches(['{', '}']))
}

pub(crate) fn review_withdrawal_verified(
    adapter: &AdapterResult,
    pr: &PullRequestKey,
    expected_branch: Option<&str>,
    reviewer_aliases: &[&str],
) -> bool {
    if !adapter.adapter().supports_forge(pr.forge()) {
        return false;
    }
    let degraded = DomainDegradedScopes::from_adapter_result(adapter);
    if degraded.covers_pr(pr)
        || adapter
            .partial_errors()
            .iter()
            .any(|error| error.code().map(ErrorCode::as_str) == Some(POLL_INTERVAL_CODE))
    {
        return false;
    }
    let Some(current) = adapter
        .pull_requests()
        .iter()
        .find(|current| &current.key() == pr)
    else {
        return false;
    };
    if current.state() != PullRequestState::Open {
        return false;
    }
    if expected_branch.is_some_and(|branch| {
        current
            .source_branch()
            .is_none_or(|source| source.as_str() != branch)
    }) {
        return false;
    }
    let assignments = current.reviewer_assignments();
    let requested = current.requested_reviewers();
    if assignments.is_none() && requested.is_none() {
        return false;
    }
    let mut aliases: Vec<&str> = reviewer_aliases
        .iter()
        .copied()
        .filter(|alias| !alias.trim().is_empty())
        .collect();
    if let Some(viewer) = current.review_viewer() {
        aliases.push(viewer.as_str());
    }
    if aliases.is_empty() {
        return false;
    }
    let matches_reviewer = |candidate: &str| {
        aliases
            .iter()
            .any(|expected| same_actor(candidate, expected))
    };
    if let Some(assignments) = assignments
        && assignments.iter().any(|entry| {
            entry
                .aliases
                .iter()
                .any(|alias| matches_reviewer(alias.as_str()))
        })
    {
        return false;
    }
    if let Some(requested) = requested
        && requested
            .iter()
            .any(|actor| matches_reviewer(actor.as_str()))
    {
        return false;
    }
    true
}

pub(in crate::run) fn is_stopped_direct_review(
    state: &MachineState,
    decision: &DecisionRecord,
) -> bool {
    let [event @ EventId::PullRequestHead { .. }] = decision.event_ids() else {
        return false;
    };
    state
        .planning()
        .direct_reviews
        .get(event)
        .and_then(|review| review.stopped.as_ref())
        .is_some_and(|stop| stop.decision_id == *decision.id())
}

pub(in crate::run) fn review_account<'a>(
    pr: &'a PullRequest,
    policy: &'a PlanPolicy,
) -> Option<&'a str> {
    let configured = policy.requested_reviewer(pr.repository())?;
    let explicit = policy
        .workflow_resolutions
        .get(pr.repository())
        .and_then(|resolution| resolution.resolved.review.as_ref())
        .is_some();
    if pr.forge() == agent_supervisor_domain::Forge::Bitbucket && !explicit {
        Some(pr.review_viewer()?.as_str())
    } else {
        Some(configured)
    }
}

pub(in crate::run) fn awaits_review(pr: &PullRequest, policy: &PlanPolicy) -> Option<bool> {
    if pr.state() != PullRequestState::Open
        || pr.is_draft()
        || policy.requested_reviewer(pr.repository()).is_none()
    {
        return Some(false);
    }
    let reviewer = review_account(pr, policy)?;
    let same_actor = |id: &str| {
        id.trim_matches(['{', '}'])
            .eq_ignore_ascii_case(reviewer.trim_matches(['{', '}']))
    };
    Some(
        !same_actor(pr.author().as_str())
            && pr
                .requested_reviewers()?
                .iter()
                .any(|id| same_actor(id.as_str())),
    )
}

pub(in crate::run) fn requested_reviews(
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionRecord>, RunError> {
    let kind = DecisionKind::parse(REVIEW_REQUESTED).map_err(RunError::Store)?;
    let mut reviews = Vec::new();
    for adapter in &inputs.adapter_results {
        for pr in adapter.pull_requests() {
            if awaits_review(pr, policy) != Some(true)
                || inputs
                    .degraded
                    .get(&adapter.adapter())
                    .is_none_or(|scope| scope.covers_pr(&pr.key()))
                || policy
                    .workflow_resolutions
                    .get(pr.repository())
                    .is_some_and(|resolution| {
                        matches!(
                            crate::run::dispatch::target_scope(
                                &resolution.resolved,
                                agent_supervisor_planning::CandidateKind::Review,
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
            let key = pr.key();
            let summary = text(format!("Review requested on {key}"))?;
            let events = vec![EventId::PullRequestHead {
                pr: key,
                head_sha: pr.head_sha().clone(),
            }];
            let id = derive_decision_id(&kind, &events).map_err(RunError::Store)?;
            reviews.push(
                DecisionRecord::new_pending(id, kind.clone(), events, summary, inputs.now.clone())
                    .map_err(RunError::Store)?,
            );
        }
    }
    Ok(reviews)
}

pub(in crate::run) fn resume_parked_reviews(
    state: &mut MachineState,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Result<(), RunError> {
    let ids: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision.is_parked_review_request()
                && !crate::run::dispatch::is_review_verdict_wait(decision)
                && !crate::run::dispatch::is_review_overlap_wait(decision)
                && !crate::run::dispatch::is_dispatch_human_wait(decision)
                && !has_handled_review(state, decision)
                && !is_stopped_direct_review(state, decision)
        })
        .filter(|decision| review_is_justified(state, &inputs.degraded, decision, policy))
        .filter(|decision| {
            let Some(candidate) =
                crate::run::planning::decision_candidate(decision, state, &inputs.herdr_snapshot)
            else {
                return false;
            };
            candidate.repository.as_ref().is_some_and(|repository| {
                policy.repositories.get(repository).is_some_and(|rule| {
                    rule.policy != agent_supervisor_planning::RepositoryPolicy::Observe
                }) && policy
                    .workflow_resolutions
                    .get(repository)
                    .is_some_and(|resolution| {
                        !matches!(
                            crate::run::dispatch::planning_pr_scope(
                                &resolution.resolved,
                                candidate.kind,
                                Some(&candidate.id),
                                Some(decision),
                                state,
                            ),
                            crate::run::dispatch::PrScopeOutcome::ExcludedByPolicy(_)
                        ) && crate::run::dispatch::direct_review_step(
                            &resolution.resolved,
                            &candidate,
                            decision,
                            state,
                        )
                    })
            })
        })
        .filter(|decision| {
            !state.planning().executions.values().any(|execution| {
                execution.decision_id == decision.id().as_str() && execution.submitted
            })
        })
        .map(|decision| decision.id().clone())
        .collect();
    for id in ids {
        state
            .resume_parked_review_request(&id, inputs.now.clone())
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(in crate::run) fn review_is_justified(
    state: &MachineState,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    decision: &DecisionRecord,
    policy: &PlanPolicy,
) -> bool {
    let [EventId::PullRequestHead { pr, head_sha }] = decision.event_ids() else {
        return false;
    };
    if is_stopped_direct_review(state, decision) {
        return false;
    }
    let is_recovery = crate::run::dispatch::is_merge_queue_recovery_decision(decision);
    if !is_recovery
        && !decision.id().as_str().starts_with("relaunch-")
        && !decision.id().as_str().starts_with("review_recheck-")
        && has_handled_review(state, decision)
    {
        return false;
    }
    state.adapters().values().any(|adapter| {
        refreshed
            .get(&adapter.adapter())
            .is_some_and(|scope| !scope.covers_pr(pr))
            && adapter.pull_requests().iter().any(|current| {
                &current.key() == pr
                    && current.head_sha() == head_sha
                    && if is_recovery {
                        crate::run::dispatch::is_merge_queue_recovery_eligible(
                            state, current, policy,
                        )
                    } else {
                        awaits_review(current, policy) == Some(true)
                    }
            })
    })
}

fn has_handled_review(state: &MachineState, decision: &DecisionRecord) -> bool {
    state.history().iter().any(|previous| {
        previous.status() == DecisionStatus::Handled
            && previous.kind().as_str() == REVIEW_REQUESTED
            && previous.event_ids() == decision.event_ids()
    })
}
