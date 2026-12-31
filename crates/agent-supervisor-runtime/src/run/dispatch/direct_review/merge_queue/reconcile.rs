use agent_supervisor_domain::{EventId, NonEmptyText, PullRequest, PullRequestState, Timestamp};
use agent_supervisor_forge::dispatch::{
    ApprovedMergeQueueState, MergeQueueStatus, ReviewVerdict, approved_merge_queue_state,
};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, MachineState};

use super::{
    super::{
        super::{CommandRunnerBridge, DispatchCommand, WorkflowDispatcher, review_yield},
        CHANGED_REVIEWER, DirectReviewStep, REVIEWER_QUESTION, UNCERTAIN_SUBMISSION, note,
        park_review, same_account,
    },
    MAX_RECOVERY_ATTEMPTS, MERGE_QUEUE_RECOVERY_LIMIT, ensure_recovery_direct_review,
    has_active_review_session, has_stopped_or_disposed_review, has_unanswered_human_question,
    is_merge_queue_limit_wait, live_target_allowed, park_recovery_limit_decision,
    policy_allows_direct_review_recovery, pr_recovery_attempts, resolve_review_step_for_pr,
    schedule_recovery_decision, supervisor_review_for_pr,
};
use crate::{
    plan::PlanPolicy,
    run::{RunError, WakeupBatch, human, planning},
};

impl<C: DispatchCommand> WorkflowDispatcher<C> {
    pub(in crate::run::dispatch::direct_review) fn observe_approved_queue(
        &self,
        pr: &PullRequest,
        reviewer: &str,
    ) -> Result<ApprovedMergeQueueState, String> {
        approved_merge_queue_state(
            &CommandRunnerBridge(&self.commands),
            self.config.bkt_context.as_deref(),
            &pr.key(),
            pr.head_sha(),
            pr.destination_branch().map(NonEmptyText::as_str),
            reviewer,
        )
    }

    pub(in crate::run::dispatch::direct_review) fn reconcile_active_recovery(
        &self,
        state: &mut MachineState,
        pr: &PullRequest,
        decision: &DecisionRecord,
        policy: &PlanPolicy,
        herdr: &HerdrSnapshot,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        let event = pr.head_event_id();
        let work_id = planning::pr_work_id(&pr.key().to_string(), state);
        if (decision.status() == DecisionStatus::Sent
            || decision.has_unverified_direct_submission())
            && review_yield::park_in_flight_overlap_with_recovery(
                state, decision, pr, policy, now, true,
            )?
            || has_active_review_session(state, pr, &work_id, herdr)
        {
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
            .is_some_and(|ctx| ctx.question.is_some())
        {
            if decision.status() != DecisionStatus::AwaitingHuman {
                park_review(state, decision, now, REVIEWER_QUESTION)?;
            }
            return Ok(());
        }
        if has_unanswered_human_question(state, pr, &work_id, Some(decision.id()))
            || !policy_allows_direct_review_recovery(pr, policy)
            || has_stopped_or_disposed_review(state, &pr.key())
        {
            return Ok(());
        }
        let Some(reviewer) = human::review_account(pr, policy) else {
            return Ok(());
        };
        if let Some(recorded) = supervisor_review_for_pr(state, &pr.key(), &event)
            && !same_account(&recorded.reviewer, reviewer)
        {
            if decision.status() == DecisionStatus::Sent {
                park_review(state, decision, now, CHANGED_REVIEWER)?;
            }
            return Ok(());
        }
        let Ok(live) = self.observe_approved_queue(pr, reviewer) else {
            return Ok(());
        };
        if !live.head_matches {
            return Ok(());
        }
        self.apply_live_recovery_state(state, pr, &event, decision, reviewer, &live, policy, now)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reconciles live queue state transitions against the active recovery decision"
    )]
    fn apply_live_recovery_state(
        &self,
        state: &mut MachineState,
        pr: &PullRequest,
        event: &EventId,
        decision: &DecisionRecord,
        reviewer: &str,
        live: &ApprovedMergeQueueState,
        policy: &PlanPolicy,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        if !live.is_open_ready()
            || !live.approved_by_reviewer
            || live.queue == MergeQueueStatus::NotConfigured
            || !live_target_allowed(pr, live, policy)
        {
            if decision.status() != DecisionStatus::AwaitingHuman
                || is_merge_queue_limit_wait(decision)
            {
                state
                    .mark_decision_obsolete(
                        decision.id(),
                        now.clone(),
                        note("Approved pull request no longer requires merge queue recovery")?,
                    )
                    .map_err(RunError::Store)?;
            }
            return Ok(());
        }
        if live.queue == MergeQueueStatus::Queued {
            if decision.status() == DecisionStatus::Sent {
                if self.observe_verdict(pr, reviewer) == Ok(ReviewVerdict::Published)
                    && let Some(review) = state.planning_mut().direct_reviews.get_mut(event)
                {
                    review.verdict_observed = true;
                }
                state
                    .mark_direct_decision_completed(
                        decision.id(),
                        now.clone(),
                        note("Approved pull request entered the merge queue")?,
                    )
                    .map_err(RunError::Store)?;
            } else if decision.status() == DecisionStatus::Pending
                || is_merge_queue_limit_wait(decision)
            {
                state
                    .mark_decision_obsolete(
                        decision.id(),
                        now.clone(),
                        note("Approved pull request entered the merge queue")?,
                    )
                    .map_err(RunError::Store)?;
            }
            return Ok(());
        }
        let used = pr_recovery_attempts(state, &pr.key());
        match decision.status() {
            DecisionStatus::Pending | DecisionStatus::Sent if used >= MAX_RECOVERY_ATTEMPTS => {
                park_review(state, decision, now, MERGE_QUEUE_RECOVERY_LIMIT)
            }
            DecisionStatus::Sent => state
                .requeue_decision_pending(
                    decision.id(),
                    now.clone(),
                    note("Approved pull request remains open outside the merge queue")?,
                )
                .map_err(RunError::Store),
            DecisionStatus::AwaitingHuman
            | DecisionStatus::Pending
            | DecisionStatus::Claimed
            | DecisionStatus::Handled
            | DecisionStatus::Obsolete => Ok(()),
        }
    }

    pub(in crate::run::dispatch::direct_review) fn maybe_schedule_merge_queue_recovery(
        &self,
        state: &mut MachineState,
        pr: &PullRequest,
        event: &EventId,
        policy: &PlanPolicy,
        herdr: &HerdrSnapshot,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        if pr.state() != PullRequestState::Open
            || pr.is_draft()
            || !policy_allows_direct_review_recovery(pr, policy)
        {
            return Ok(());
        }
        let key = pr.key();
        if state.decisions().iter().any(|decision| {
            decision.kind().as_str() == human::REVIEW_REQUESTED
                && decision
                    .event_ids()
                    .iter()
                    .any(|item| item.pull_request() == Some(&key))
        }) {
            return Ok(());
        }
        let Some(reviewer) = human::review_account(pr, policy) else {
            return Ok(());
        };
        if same_account(pr.author().as_str(), reviewer) {
            return Ok(());
        }
        let Some(recorded) = supervisor_review_for_pr(state, &key, event).cloned() else {
            return Ok(());
        };
        if !same_account(&recorded.reviewer, reviewer) {
            return Ok(());
        }
        let Some((work_id, step)) = resolve_review_step_for_pr(state, event, policy, herdr, now)
        else {
            return Ok(());
        };
        let pr_work_key = format!("pr:{key}");
        if state.planning().ignored_work.contains(&work_id)
            || state.planning().ignored_work.contains(&pr_work_key)
            || has_unanswered_human_question(state, pr, &work_id, None)
            || has_active_review_session(state, pr, &work_id, herdr)
        {
            return Ok(());
        }
        if matches!(
            review_yield::evaluate_pull_request_with_recovery(pr, policy, true),
            review_yield::ReviewYieldEvaluation::YieldToOthers { .. }
                | review_yield::ReviewYieldEvaluation::Incomplete
        ) {
            return Ok(());
        }
        let Ok(live) = self.observe_approved_queue(pr, reviewer) else {
            return Ok(());
        };
        if !live.is_open_ready()
            || !live.head_matches
            || !live.approved_by_reviewer
            || live.queue != MergeQueueStatus::OutsideQueue
            || !live_target_allowed(pr, &live, policy)
        {
            return Ok(());
        }
        let used = pr_recovery_attempts(state, &key);
        ensure_recovery_direct_review(state, event, reviewer, &step.result, used);
        if used >= MAX_RECOVERY_ATTEMPTS {
            park_recovery_limit_decision(state, event, used, now)
        } else {
            schedule_recovery_decision(state, event, &work_id, &step.result, now)
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "approved missing-verdict recovery joins decision, queue observation, session state and policy"
    )]
    pub(in crate::run::dispatch::direct_review) fn reconcile_approved_missing_verdict(
        &self,
        state: &mut MachineState,
        pr: &PullRequest,
        event: &EventId,
        decision: &DecisionRecord,
        work_id: &str,
        step_result: &str,
        reviewer: &str,
        policy: &PlanPolicy,
        herdr: &HerdrSnapshot,
        now: &Timestamp,
    ) -> Result<bool, RunError> {
        if pr.state() != PullRequestState::Open
            || pr.is_draft()
            || !policy_allows_direct_review_recovery(pr, policy)
            || has_stopped_or_disposed_review(state, &pr.key())
        {
            return Ok(false);
        }
        if decision.has_unverified_direct_submission() {
            state
                .verify_direct_submission(decision.id())
                .map_err(RunError::Store)?;
            park_review(state, decision, now, UNCERTAIN_SUBMISSION)?;
            return Ok(true);
        }
        if decision
            .human_context()
            .is_some_and(|ctx| ctx.question.is_some())
        {
            park_review(state, decision, now, REVIEWER_QUESTION)?;
            return Ok(true);
        }
        if has_unanswered_human_question(state, pr, work_id, Some(decision.id()))
            || has_active_review_session(state, pr, work_id, herdr)
        {
            return Ok(true);
        }
        let Ok(live) = self.observe_approved_queue(pr, reviewer) else {
            return Ok(true);
        };
        if !live.is_open_ready()
            || !live.head_matches
            || !live.approved_by_reviewer
            || live.queue == MergeQueueStatus::NotConfigured
            || !live_target_allowed(pr, &live, policy)
        {
            return Ok(false);
        }
        if live.queue == MergeQueueStatus::Queued {
            return Ok(true);
        }
        let used = pr_recovery_attempts(state, &pr.key());
        ensure_recovery_direct_review(state, event, reviewer, step_result, used);
        if used >= MAX_RECOVERY_ATTEMPTS {
            park_review(state, decision, now, MERGE_QUEUE_RECOVERY_LIMIT)?;
            return Ok(true);
        }
        state
            .mark_decision_obsolete(
                decision.id(),
                now.clone(),
                note(
                    "Approved pull request left open outside the merge queue; scheduling recovery",
                )?,
            )
            .map_err(RunError::Store)?;
        schedule_recovery_decision(state, event, work_id, step_result, now)?;
        Ok(true)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "pre-launch merge queue recovery verifies reviewer, policy, attempt limit and live queue state"
    )]
    pub(in crate::run::dispatch::direct_review) fn may_launch_merge_queue_recovery(
        &self,
        state: &mut MachineState,
        batch: &WakeupBatch,
        candidate: &Candidate,
        decision: &DecisionRecord,
        pr: &PullRequest,
        step: &DirectReviewStep,
        reviewer: &str,
        policy: &PlanPolicy,
    ) -> Result<bool, RunError> {
        let event = pr.head_event_id();
        let key = pr.key();
        if pr.state() != PullRequestState::Open
            || pr.is_draft()
            || same_account(pr.author().as_str(), reviewer)
            || !policy_allows_direct_review_recovery(pr, policy)
            || has_stopped_or_disposed_review(state, &key)
            || has_unanswered_human_question(state, pr, &candidate.work_id, Some(decision.id()))
        {
            return Ok(false);
        }
        let Some(recorded) = supervisor_review_for_pr(state, &key, &event).cloned() else {
            return Ok(false);
        };
        if !same_account(&recorded.reviewer, reviewer) {
            park_review(state, decision, &batch.evaluated_at, CHANGED_REVIEWER)?;
            return Ok(false);
        }
        if !review_yield::check_direct_review_pre_dispatch(
            &self.commands,
            self.config.bkt_context.as_deref(),
            state,
            batch,
            pr,
            reviewer,
            policy,
        )? {
            return Ok(false);
        }
        let used = pr_recovery_attempts(state, &key);
        let authorized_continuation = state
            .planning()
            .direct_reviews
            .get(&event)
            .and_then(|review| review.continuation.as_ref())
            .is_some_and(|continuation| {
                !continuation.consumed && continuation.decision_id == *decision.id()
            });
        if used >= MAX_RECOVERY_ATTEMPTS && !authorized_continuation {
            park_review(
                state,
                decision,
                &batch.evaluated_at,
                MERGE_QUEUE_RECOVERY_LIMIT,
            )?;
            return Ok(false);
        }
        let Ok(live) = self.observe_approved_queue(pr, reviewer) else {
            return Ok(false);
        };
        if !live.head_matches {
            return Ok(false);
        }
        if !live.is_open_ready()
            || !live.approved_by_reviewer
            || live.queue == MergeQueueStatus::NotConfigured
            || !live_target_allowed(pr, &live, policy)
        {
            state
                .mark_decision_obsolete(
                    decision.id(),
                    batch.evaluated_at.clone(),
                    note("Approved pull request no longer requires merge queue recovery")?,
                )
                .map_err(RunError::Store)?;
            return Ok(false);
        }
        if live.queue == MergeQueueStatus::Queued {
            state
                .mark_decision_obsolete(
                    decision.id(),
                    batch.evaluated_at.clone(),
                    note("Approved pull request entered the merge queue")?,
                )
                .map_err(RunError::Store)?;
            return Ok(false);
        }
        ensure_recovery_direct_review(state, &event, reviewer, &step.result, used);
        Ok(true)
    }
}
