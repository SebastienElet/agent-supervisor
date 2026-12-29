use agent_supervisor_domain::{EventId, PullRequest, Timestamp};
use agent_supervisor_forge::dispatch::ReviewVerdict;
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    planning::DirectReview,
    store::{DecisionRecord, DecisionStatus, MachineState},
};

use super::{
    super::{DispatchCommand, WorkflowDispatcher, review_yield},
    CHANGED_REVIEWER, MISSING_VERDICT, REVIEWER_QUESTION, UNCERTAIN_SUBMISSION, UNSCOPED_VERDICT,
    continuation::{is_authorized_continuation, legacy_review, recheck_legacy_review},
    direct_step, finish_review, is_delivered_direct_review, is_review_verdict_wait, note,
    park_review,
};
use crate::{
    plan::PlanPolicy,
    run::{RunError, human, planning},
};
use review_yield::same_account;

impl<C: DispatchCommand> WorkflowDispatcher<C> {
    pub(in crate::run::dispatch) fn reconcile_direct_reviews(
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
        let recorded = state.planning().direct_reviews.get(&event);
        if recorded.is_some_and(|review| review.verdict_observed) {
            return Ok(());
        }
        let recorded_reviewer = recorded.map(|review| review.reviewer.clone());
        let requested = human::awaits_review(pr, policy);
        if review_yield::reconcile_pending_withdrawal(
            &self.commands,
            self.config.bkt_context.as_deref(),
            state,
            pr,
            &event,
            policy,
            now,
        )? {
            return Ok(());
        }
        let Some(decision) = review_to_reconcile(state, &event, requested).cloned() else {
            return Ok(());
        };
        let Some(candidate) = planning::decision_candidate(&decision, state, herdr) else {
            return Ok(());
        };
        let Some(step) = direct_step(state, policy, &candidate, &decision) else {
            return Ok(());
        };
        if (decision.status() == DecisionStatus::Sent
            || decision.has_unverified_direct_submission())
            && review_yield::park_in_flight_overlap(state, &decision, pr, policy, now)?
            || has_unconfirmed_execution(state, &candidate.work_id, decision.id().as_str())
        {
            return Ok(());
        }
        let Some(reviewer) = human::review_account(pr, policy) else {
            return Ok(());
        };
        let authorized_continuation = is_authorized_continuation(state, &event, &decision);
        if recorded_reviewer
            .as_deref()
            .is_some_and(|recorded| !same_account(recorded, reviewer))
        {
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
                stopped: None,
                disposition: None,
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

fn has_unconfirmed_execution(state: &MachineState, work_id: &str, decision_id: &str) -> bool {
    state
        .planning()
        .executions
        .get(work_id)
        .is_some_and(|execution| {
            execution.decision_id == decision_id && !execution.is_completion_confirmed()
        })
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
        return park_review(state, decision, now, UNSCOPED_VERDICT);
    }
    if authorized_continuation {
        return Ok(());
    }
    if decision.has_unverified_direct_submission() {
        state
            .verify_direct_submission(decision.id())
            .map_err(RunError::Store)?;
        return park_review(state, decision, now, UNCERTAIN_SUBMISSION);
    }
    if decision
        .human_context()
        .is_some_and(|context| context.question.is_some())
    {
        return park_review(state, decision, now, REVIEWER_QUESTION);
    }
    if u32::from(attempts) >= limit {
        return park_review(state, decision, now, MISSING_VERDICT);
    }
    if decision.status() == DecisionStatus::Sent {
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
    let Some(decision) = state.decisions().iter().find(|decision| {
        decision.kind().as_str() == human::REVIEW_REQUESTED
            && decision.event_ids() == std::slice::from_ref(event)
    }) else {
        return (requested == Some(true))
            .then(|| legacy_review(state, event))
            .flatten();
    };
    if human::is_stopped_direct_review(state, decision) {
        return None;
    }
    let active_direct = is_delivered_direct_review(decision)
        && (decision.status() == DecisionStatus::Sent
            || decision.has_unverified_direct_submission());
    (active_direct
        || is_review_verdict_wait(decision)
        || is_authorized_continuation(state, event, decision)
        || review_yield::is_review_overlap_wait(decision))
    .then_some(decision)
}
