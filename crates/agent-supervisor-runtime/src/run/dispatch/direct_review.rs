mod continuation;

pub(super) use continuation::append_continuation_note;
use continuation::is_authorized_continuation;
pub(in crate::run) use continuation::is_direct_review_continuation;

use agent_supervisor_domain::{EventId, NonEmptyText, PullRequest, Timestamp};
use agent_supervisor_forge::dispatch::{ReviewVerdict, review_verdict};
use agent_supervisor_planning::{Candidate, RepositoryPolicy};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    control::REVIEWER_QUESTION_WAIT_REASON,
    derive_decision_id,
    planning::DirectReview,
    store::{DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState},
};

use crate::{
    plan::PlanPolicy,
    run::{RunError, human, planning},
};

use super::{CommandRunnerBridge, DispatchCommand, WorkflowDispatcher, ci, workflow};

const MAX_ATTEMPTS: u8 = 2;
const MISSING_VERDICT: &str = "Review verdict missing after the direct review attempt limit";
const UNSCOPED_VERDICT: &str = "Review commit comment cannot be attributed to this pull request";
const UNCERTAIN_SUBMISSION: &str = "Review verdict missing after an unverified direct submission";
const REVIEWER_QUESTION: &str = REVIEWER_QUESTION_WAIT_REASON;
const CHANGED_REVIEWER: &str = "The reviewing account changed on the reviewed head";
const LEGACY_COMPLETION: &str = "Workflow step completed";

pub(in crate::run) fn is_delivered_direct_review(decision: &DecisionRecord) -> bool {
    decision.kind().as_str() == human::REVIEW_REQUESTED
        && decision.delivery_channel() == Some(DeliveryChannel::Direct)
}

pub(in crate::run) fn is_review_verdict_wait(decision: &DecisionRecord) -> bool {
    decision.kind().as_str() == human::REVIEW_REQUESTED
        && decision.status() == DecisionStatus::AwaitingHuman
        && has_final_reason(
            decision,
            &[
                MISSING_VERDICT,
                UNSCOPED_VERDICT,
                UNCERTAIN_SUBMISSION,
                REVIEWER_QUESTION,
                CHANGED_REVIEWER,
            ],
        )
}

fn has_final_reason(decision: &DecisionRecord, reasons: &[&str]) -> bool {
    decision
        .transitions()
        .last()
        .and_then(|transition| transition.reason())
        .is_some_and(|reason| reasons.contains(&reason.as_str()))
}

fn note(message: &str) -> Result<NonEmptyText, RunError> {
    NonEmptyText::parse(message).map_err(RunError::Validation)
}

pub(super) fn record_attempt(
    state: &mut MachineState,
    candidate: &Candidate,
) -> Result<(), RunError> {
    let id =
        agent_supervisor_store::store::DecisionId::parse(&candidate.id).map_err(RunError::Store)?;
    let Some([event @ EventId::PullRequestHead { .. }]) =
        state.active_decision(&id).map(DecisionRecord::event_ids)
    else {
        return Err(super::error(
            "Direct review submission has no pull request head",
        ));
    };
    let event = event.clone();
    let review = state
        .planning_mut()
        .direct_reviews
        .get_mut(&event)
        .ok_or_else(|| super::error("Direct review submission has no verdict lookup"))?;
    let authorized_continuation = review
        .continuation
        .as_ref()
        .is_some_and(|continuation| !continuation.consumed && continuation.decision_id == id);
    if review.verdict_observed || (review.attempts >= MAX_ATTEMPTS && !authorized_continuation) {
        return Err(super::error(
            "Direct review already completed or at its attempt limit",
        ));
    }
    review.attempts = review.attempts.saturating_add(1);
    if let Some(continuation) = review
        .continuation
        .as_mut()
        .filter(|continuation| !continuation.consumed && continuation.decision_id == id)
    {
        continuation.consumed = true;
    }
    let step_result = review.step_result.clone();
    if let Some(results) = state
        .planning_mut()
        .step_results
        .get_mut(&candidate.work_id)
    {
        results.remove(&step_result);
    }
    Ok(())
}

impl<C: DispatchCommand> WorkflowDispatcher<C> {
    fn observe_verdict(&self, pr: &PullRequest, reviewer: &str) -> Result<ReviewVerdict, String> {
        review_verdict(
            &CommandRunnerBridge(&self.commands),
            self.config.bkt_context.as_deref(),
            &pr.key(),
            pr.head_sha(),
            reviewer,
        )
    }

    pub(super) fn may_launch_direct_review(
        &self,
        state: &mut MachineState,
        batch: &super::WakeupBatch,
        candidate: &Candidate,
        policy: &PlanPolicy,
    ) -> Result<bool, RunError> {
        let Some(decision) = batch.decisions.first() else {
            return Ok(false);
        };
        let Some(pr) = ci::decision_pull_request(decision, state) else {
            return Ok(false);
        };
        let event = pr.head_event_id();
        if decision.event_ids() != [event.clone()] {
            return Ok(false);
        }
        let Some(step) = direct_step(state, policy, candidate, decision) else {
            return Ok(false);
        };
        let Some(reviewer) = human::review_account(pr, policy).map(str::to_owned) else {
            return Ok(false);
        };
        let progress = state.planning().direct_reviews.get(&event);
        if progress.is_some_and(|review| !same_account(&review.reviewer, &reviewer)) {
            park_review(state, decision, &batch.evaluated_at, CHANGED_REVIEWER)?;
            return Ok(false);
        }
        let verdict = if progress.is_some_and(|review| review.verdict_observed) {
            ReviewVerdict::Published
        } else {
            let Ok(verdict) = self.observe_verdict(pr, &reviewer) else {
                return Ok(false);
            };
            verdict
        };
        let legacy_attempt = u8::from(legacy_review(state, &event).is_some());
        let progress = state
            .planning_mut()
            .direct_reviews
            .entry(event.clone())
            .or_insert_with(|| DirectReview {
                reviewer,
                attempts: legacy_attempt,
                step_result: step.result.clone(),
                verdict_observed: false,
                continuation: None,
            });
        match verdict {
            ReviewVerdict::Published => finish_review(
                state,
                decision,
                &event,
                &candidate.work_id,
                &batch.evaluated_at,
            )?,
            ReviewVerdict::UnscopedCommitComment => {
                park_review(state, decision, &batch.evaluated_at, UNSCOPED_VERDICT)?;
            }
            ReviewVerdict::Missing
                if u32::from(progress.attempts) >= step.limit
                    && !progress.continuation.as_ref().is_some_and(|continuation| {
                        !continuation.consumed && continuation.decision_id == *decision.id()
                    }) =>
            {
                park_review(state, decision, &batch.evaluated_at, MISSING_VERDICT)?;
            }
            ReviewVerdict::Missing => {
                progress.step_result = step.result;
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn reconcile_direct_reviews(
        &self,
        state: &mut MachineState,
        pull_requests: &[&PullRequest],
        policy: &PlanPolicy,
        herdr: &HerdrSnapshot,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        for pr in pull_requests {
            self.reconcile_direct_review(state, pr, policy, herdr, now)?;
        }
        Ok(())
    }

    fn reconcile_direct_review(
        &self,
        state: &mut MachineState,
        pr: &PullRequest,
        policy: &PlanPolicy,
        herdr: &HerdrSnapshot,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        let event = pr.head_event_id();
        let progress = state.planning().direct_reviews.get(&event);
        if progress.is_some_and(|review| review.verdict_observed) {
            return Ok(());
        }
        let requested = human::awaits_review(pr, policy);
        let Some(decision) = review_to_reconcile(state, &event, requested).cloned() else {
            return Ok(());
        };
        let Some(candidate) = planning::decision_candidate(&decision, state, herdr) else {
            return Ok(());
        };
        let Some(step) = direct_step(state, policy, &candidate, &decision) else {
            return Ok(());
        };
        if state
            .planning()
            .executions
            .get(&candidate.work_id)
            .is_some_and(|execution| {
                execution.decision_id == decision.id().as_str()
                    && !execution.is_completion_confirmed()
            })
        {
            return Ok(());
        }
        let Some(reviewer) = human::review_account(pr, policy) else {
            return Ok(());
        };
        let authorized_continuation = is_authorized_continuation(state, &event, &decision);
        if progress.is_some_and(|review| !same_account(&review.reviewer, reviewer)) {
            if decision.status() == DecisionStatus::Sent || authorized_continuation {
                park_review(state, &decision, now, CHANGED_REVIEWER)?;
            }
            return Ok(());
        }
        let Ok(verdict) = self.observe_verdict(pr, reviewer) else {
            return Ok(());
        };
        let progress = state
            .planning_mut()
            .direct_reviews
            .entry(event.clone())
            .or_insert_with(|| DirectReview {
                reviewer: reviewer.to_owned(),
                attempts: 1,
                step_result: step.result,
                verdict_observed: false,
                continuation: None,
            });
        if verdict == ReviewVerdict::Published {
            return finish_review(state, &decision, &event, &candidate.work_id, now);
        }
        if requested == Some(false) {
            state
                .mark_decision_obsolete(
                    decision.id(),
                    now.clone(),
                    note("The review request is no longer current")?,
                )
                .map_err(RunError::Store)?;
            return Ok(());
        }
        if requested != Some(true) || decision.status() == DecisionStatus::AwaitingHuman {
            return Ok(());
        }
        let attempts = progress.attempts;
        let step_result = progress.step_result.clone();
        let decision = if decision.status() == DecisionStatus::Handled {
            let Some(recheck) =
                recheck_legacy_review(state, &decision, &candidate.work_id, &step_result, now)?
            else {
                return Ok(());
            };
            recheck
        } else {
            decision
        };
        reconcile_unresolved_verdict(
            state,
            &decision,
            verdict,
            authorized_continuation,
            attempts,
            step.limit,
            now,
        )
    }
}

fn reconcile_unresolved_verdict(
    state: &mut MachineState,
    decision: &DecisionRecord,
    verdict: ReviewVerdict,
    authorized_continuation: bool,
    attempts: u8,
    limit: u32,
    now: &Timestamp,
) -> Result<(), RunError> {
    if verdict == ReviewVerdict::UnscopedCommitComment {
        park_review(state, decision, now, UNSCOPED_VERDICT)?;
    } else if authorized_continuation {
        return Ok(());
    } else if decision.has_unverified_direct_submission() {
        state
            .verify_direct_submission(decision.id())
            .map_err(RunError::Store)?;
        park_review(state, decision, now, UNCERTAIN_SUBMISSION)?;
    } else if decision
        .human_context()
        .is_some_and(|context| context.question.is_some())
    {
        park_review(state, decision, now, REVIEWER_QUESTION)?;
    } else if u32::from(attempts) >= limit {
        park_review(state, decision, now, MISSING_VERDICT)?;
    } else if decision.status() == DecisionStatus::Sent {
        state
            .requeue_decision_pending(
                decision.id(),
                now.clone(),
                note("Review verdict missing on the reviewed head")?,
            )
            .map_err(RunError::Store)?;
    }
    Ok(())
}

fn review_to_reconcile<'a>(
    state: &'a MachineState,
    event: &EventId,
    requested: Option<bool>,
) -> Option<&'a DecisionRecord> {
    let current = state.decisions().iter().find(|decision| {
        decision.kind().as_str() == human::REVIEW_REQUESTED
            && decision.event_ids() == std::slice::from_ref(event)
    });
    match current {
        Some(decision)
            if (is_delivered_direct_review(decision)
                && (decision.status() == DecisionStatus::Sent
                    || decision.has_unverified_direct_submission()))
                || is_review_verdict_wait(decision)
                || is_authorized_continuation(state, event, decision) =>
        {
            Some(decision)
        }
        None if requested == Some(true) => legacy_review(state, event),
        _ => None,
    }
}

fn legacy_review<'a>(state: &'a MachineState, event: &EventId) -> Option<&'a DecisionRecord> {
    state.history().iter().rev().find(|previous| {
        is_delivered_direct_review(previous)
            && previous.status() == DecisionStatus::Handled
            && previous.event_ids() == std::slice::from_ref(event)
            && has_final_reason(previous, &[LEGACY_COMPLETION])
    })
}

fn recheck_legacy_review(
    state: &mut MachineState,
    previous: &DecisionRecord,
    work: &str,
    step_result: &str,
    now: &Timestamp,
) -> Result<Option<DecisionRecord>, RunError> {
    let kind = DecisionKind::parse("review_recheck").map_err(RunError::Store)?;
    let id = derive_decision_id(&kind, previous.event_ids()).map_err(RunError::Store)?;
    if state.find_decision(&id).is_some() {
        return Ok(None);
    }
    let recheck = DecisionRecord::new_pending(
        id,
        previous.kind().clone(),
        previous.event_ids().to_vec(),
        note("Previously completed review has no verified verdict")?,
        now.clone(),
    )
    .map_err(RunError::Store)?;
    state
        .insert_pending_decision(recheck.clone())
        .map_err(RunError::Store)?;
    if let Some(results) = state.planning_mut().step_results.get_mut(work) {
        results.remove(step_result);
    }
    Ok(Some(recheck))
}

fn same_account(first: &str, second: &str) -> bool {
    first
        .trim_matches(['{', '}'])
        .eq_ignore_ascii_case(second.trim_matches(['{', '}']))
}

struct DirectReviewStep {
    result: String,
    limit: u32,
}

fn direct_step(
    state: &MachineState,
    policy: &PlanPolicy,
    candidate: &Candidate,
    decision: &DecisionRecord,
) -> Option<DirectReviewStep> {
    let repository = candidate.repository.as_ref()?;
    if policy.repositories.get(repository)?.policy == RepositoryPolicy::Observe {
        return None;
    }
    let resolution = policy.workflow_resolutions.get(repository)?;
    if resolution.resolved.review.is_some() {
        return None;
    }
    let (workflow, step, definition) =
        workflow::selected_step(&resolution.resolved, candidate, Some(decision), state).ok()?;
    if definition.action != Some(agent_supervisor_config::Action::Agent) {
        return None;
    }
    let limit = u32::from(MAX_ATTEMPTS);
    Some(DirectReviewStep {
        result: format!("steps.{workflow}.{step}.result"),
        limit: definition
            .max_visits
            .map_or(limit, |visits| limit.min(visits)),
    })
}

fn finish_review(
    state: &mut MachineState,
    decision: &DecisionRecord,
    event: &EventId,
    work: &str,
    now: &Timestamp,
) -> Result<(), RunError> {
    let review = state
        .planning_mut()
        .direct_reviews
        .get_mut(event)
        .ok_or_else(|| super::error("Verified review verdict has no matching review"))?;
    review.verdict_observed = true;
    let step_result = review.step_result.clone();
    state
        .planning_mut()
        .step_results
        .entry(work.to_owned())
        .or_default()
        .insert(step_result, "completed".to_owned());
    if decision.status() != DecisionStatus::Handled {
        state
            .mark_direct_decision_completed(
                decision.id(),
                now.clone(),
                note("Review verdict observed on the reviewed head")?,
            )
            .map_err(RunError::Store)?;
    }
    Ok(())
}

fn park_review(
    state: &mut MachineState,
    decision: &DecisionRecord,
    now: &Timestamp,
    reason: &str,
) -> Result<(), RunError> {
    state
        .await_decision_human(decision.id(), now.clone(), note(reason)?)
        .map_err(RunError::Store)
}
