mod continuation;
mod merge_queue;
mod reconcile;
mod session;

pub(super) use continuation::append_continuation_note;
pub(in crate::run) use continuation::is_direct_review_continuation;
use continuation::legacy_review;
use merge_queue::{
    MAX_RECOVERY_ATTEMPTS, MERGE_QUEUE_RECOVERY_LIMIT, has_stopped_or_disposed_review,
    pr_recovery_attempts,
};
pub(in crate::run) use merge_queue::{
    is_merge_queue_recovery_decision, is_merge_queue_recovery_eligible,
};
use review_yield::same_account;

use agent_supervisor_domain::{EventId, NonEmptyText, PullRequest, Timestamp};
use agent_supervisor_forge::dispatch::{ReviewVerdict, review_verdict};
use agent_supervisor_planning::{Candidate, RepositoryPolicy};
use agent_supervisor_store::{
    control::REVIEWER_QUESTION_WAIT_REASON,
    planning::DirectReview,
    store::{DecisionRecord, DecisionStatus, DeliveryChannel, MachineState},
};

use crate::{
    plan::PlanPolicy,
    run::{RunError, human},
};

use super::{CommandRunnerBridge, DispatchCommand, WorkflowDispatcher, ci, review_yield, workflow};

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
                MERGE_QUEUE_RECOVERY_LIMIT,
            ],
        )
}

pub(super) fn is_uncertain_submission_wait(decision: &DecisionRecord) -> bool {
    is_delivered_direct_review(decision)
        && decision.status() == DecisionStatus::AwaitingHuman
        && has_final_reason(decision, &[UNCERTAIN_SUBMISSION])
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
    let Some(decision) = state.active_decision(&id).cloned() else {
        return Err(super::error(
            "Direct review submission has no active decision",
        ));
    };
    let [event @ EventId::PullRequestHead { pr, .. }] = decision.event_ids() else {
        return Err(super::error(
            "Direct review submission has no pull request head",
        ));
    };
    let event = event.clone();
    let pr = pr.clone();
    let is_recovery = is_merge_queue_recovery_decision(&decision);
    let prior_recoveries = pr_recovery_attempts(state, &pr);
    if is_recovery && has_stopped_or_disposed_review(state, &pr) {
        return Err(super::error("Direct review has an explicit stop recorded"));
    }
    let Some(review) = state.planning_mut().direct_reviews.get_mut(&event) else {
        return Err(super::error(
            "Direct review submission has no verdict lookup",
        ));
    };
    let authorized_continuation = review
        .continuation
        .as_ref()
        .is_some_and(|continuation| !continuation.consumed && continuation.decision_id == id);
    if review
        .stopped
        .as_ref()
        .is_some_and(|stop| stop.decision_id == id)
    {
        return Err(super::error("Direct review has an explicit stop recorded"));
    }
    review.stopped = None;
    if is_recovery {
        if prior_recoveries >= MAX_RECOVERY_ATTEMPTS && !authorized_continuation {
            return Err(super::error(
                "Direct review merge queue recovery attempt limit reached",
            ));
        }
        review.recovery_attempts = prior_recoveries.saturating_add(1);
    } else if review.verdict_observed
        || (review.attempts >= MAX_ATTEMPTS && !authorized_continuation)
    {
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
        let Some(pr) = ci::decision_pull_request(decision, state).cloned() else {
            return Ok(false);
        };
        let event = pr.head_event_id();
        if decision.event_ids() != [event.clone()] {
            return Ok(false);
        }
        let Some(step) = direct_step(state, policy, candidate, decision) else {
            return Ok(false);
        };
        let Some(reviewer) = human::review_account(&pr, policy).map(str::to_owned) else {
            return Ok(false);
        };
        if is_merge_queue_recovery_decision(decision) {
            return self.may_launch_merge_queue_recovery(
                state, batch, candidate, decision, &pr, &step, &reviewer, policy,
            );
        }
        if !review_yield::check_direct_review_pre_dispatch(
            &self.commands,
            self.config.bkt_context.as_deref(),
            state,
            batch,
            &pr,
            &reviewer,
            policy,
        )? {
            return Ok(false);
        }
        let progress = state.planning().direct_reviews.get(&event);
        if progress
            .and_then(|review| review.stopped.as_ref())
            .is_some_and(|stop| stop.decision_id == *decision.id())
        {
            return Ok(false);
        }
        if progress.is_some_and(|review| !same_account(&review.reviewer, &reviewer)) {
            park_review(state, decision, &batch.evaluated_at, CHANGED_REVIEWER)?;
            return Ok(false);
        }
        let verdict = if progress.is_some_and(|review| review.verdict_observed) {
            ReviewVerdict::Published
        } else {
            let Ok(verdict) = self.observe_verdict(&pr, &reviewer) else {
                return Ok(false);
            };
            verdict
        };
        let legacy_attempt = u8::from(legacy_review(state, &event).is_some());
        let recovery_attempts = pr_recovery_attempts(state, &pr.key());
        let progress = state
            .planning_mut()
            .direct_reviews
            .entry(event.clone())
            .or_insert_with(|| DirectReview {
                reviewer,
                attempts: legacy_attempt,
                step_result: step.result.clone(),
                verdict_observed: false,
                recovery_attempts,
                continuation: None,
                stopped: None,
                disposition: None,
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
    let Some(review) = state.planning_mut().direct_reviews.get_mut(event) else {
        return Err(super::error(
            "Verified review verdict has no matching review",
        ));
    };
    if review
        .stopped
        .as_ref()
        .is_some_and(|stop| stop.decision_id == *decision.id())
    {
        return Err(super::error(
            "Explicitly stopped direct review cannot claim a delivered verdict",
        ));
    }
    review.stopped = None;
    review.verdict_observed = true;
    let step_result = review.step_result.clone();
    state
        .planning_mut()
        .step_results
        .entry(work.to_owned())
        .or_default()
        .insert(step_result, "completed".to_owned());
    let reason = note("Review verdict observed on the reviewed head")?;
    if decision.status() != DecisionStatus::Handled
        && state.active_decision(decision.id()).is_some()
    {
        state
            .mark_direct_decision_completed(decision.id(), now.clone(), reason.clone())
            .map_err(RunError::Store)?;
    }
    retire_settled_review_decisions(state, event, work, now, &reason)
}

fn settle_descendant_review(
    state: &mut MachineState,
    launch_decision: &DecisionRecord,
    launch_event: &EventId,
    verdict_event: &EventId,
    work: &str,
    now: &Timestamp,
) -> Result<(), RunError> {
    let Some(review) = state.planning_mut().direct_reviews.get_mut(launch_event) else {
        return Err(super::error(
            "Verified review verdict has no matching review",
        ));
    };
    if review
        .stopped
        .as_ref()
        .is_some_and(|stop| stop.decision_id == *launch_decision.id())
    {
        return Err(super::error(
            "Explicitly stopped direct review cannot claim a delivered verdict",
        ));
    }
    review.stopped = None;
    review.verdict_observed = true;
    let reviewer = review.reviewer.clone();
    let step_result = review.step_result.clone();
    let recovery_attempts = verdict_event
        .pull_request()
        .map_or(review.recovery_attempts, |pr| {
            pr_recovery_attempts(state, pr)
        });
    let descendant_entry = state
        .planning_mut()
        .direct_reviews
        .entry(verdict_event.clone())
        .or_insert_with(|| DirectReview {
            reviewer,
            attempts: 1,
            step_result: step_result.clone(),
            verdict_observed: true,
            recovery_attempts,
            continuation: None,
            stopped: None,
            disposition: None,
        });
    descendant_entry.stopped = None;
    descendant_entry.verdict_observed = true;
    descendant_entry.recovery_attempts = descendant_entry.recovery_attempts.max(recovery_attempts);
    state
        .planning_mut()
        .step_results
        .entry(work.to_owned())
        .or_default()
        .insert(step_result, "completed".to_owned());
    let reason = note("Review verdict observed on the reviewed head")?;
    if launch_decision.status() != DecisionStatus::Handled
        && state.active_decision(launch_decision.id()).is_some()
    {
        state
            .mark_direct_decision_completed(launch_decision.id(), now.clone(), reason.clone())
            .map_err(RunError::Store)?;
    }
    let pending_verdict_ids: Vec<_> = state
        .decisions()
        .iter()
        .filter(|other| {
            other.kind().as_str() == human::REVIEW_REQUESTED
                && other.event_ids() == std::slice::from_ref(verdict_event)
                && !human::is_stopped_direct_review(state, other)
                && other.delivery_channel() != Some(DeliveryChannel::Webhook)
                && other.webhook_route().is_none()
        })
        .map(|other| other.id().clone())
        .collect();
    for id in pending_verdict_ids {
        if state.active_decision(&id).is_some() {
            state
                .mark_direct_decision_completed(&id, now.clone(), reason.clone())
                .map_err(RunError::Store)?;
        }
    }
    retire_settled_review_decisions(state, launch_event, work, now, &reason)?;
    retire_settled_review_decisions(state, verdict_event, work, now, &reason)
}

fn is_open_explicit_question_for_work(
    state: &MachineState,
    decision: &DecisionRecord,
    work: &str,
) -> bool {
    if !decision
        .human_context()
        .is_some_and(|context| context.explicit && context.question.is_some())
    {
        return false;
    }
    let Some(execution) = state.planning().executions.get(work) else {
        return false;
    };
    execution
        .completion
        .as_ref()
        .is_none_or(|completion| decision.created_at() >= &completion.observed_at)
}

fn retire_settled_review_decisions(
    state: &mut MachineState,
    event: &EventId,
    work: &str,
    now: &Timestamp,
    reason: &NonEmptyText,
) -> Result<(), RunError> {
    let stale_ids: Vec<_> = state
        .decisions()
        .iter()
        .filter(|other| {
            (other.kind().as_str() == "agent_question"
                && other.event_ids() == std::slice::from_ref(event)
                && !is_open_explicit_question_for_work(state, other, work))
                || (other.kind().as_str() == crate::run::KIND_DECLARED_BLOCKED
                    && other
                        .human_context()
                        .is_some_and(|context| context.work_id.as_str() == work))
        })
        .map(|other| other.id().clone())
        .collect();
    for stale_id in stale_ids {
        if state.active_decision(&stale_id).is_some() {
            state
                .mark_decision_obsolete(&stale_id, now.clone(), reason.clone())
                .map_err(RunError::Store)?;
        }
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
