use agent_supervisor_domain::{EventId, PullRequest, Timestamp};
use agent_supervisor_forge::dispatch::ReviewVerdict;
use agent_supervisor_process::{
    git::{GitDispatchPort, JsonGitAdapter},
    herdr::{HerdrCliAdapter, HerdrControlPort, HerdrSnapshot},
};
use agent_supervisor_store::{
    planning::DirectReview,
    store::{DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState},
};

use super::{
    super::{CommandRunnerBridge, DispatchCommand, WorkflowDispatcher, herdr, review_yield},
    CHANGED_REVIEWER, MISSING_VERDICT, REVIEWER_QUESTION, UNCERTAIN_SUBMISSION, UNSCOPED_VERDICT,
    continuation::{is_authorized_continuation, legacy_review, recheck_legacy_review},
    direct_step, finish_review, is_delivered_direct_review, is_merge_queue_recovery_decision,
    is_review_verdict_wait,
    merge_queue::pr_recovery_attempts,
    note, park_review, settle_descendant_review,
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
        if let Some(recovery) = state
            .decisions()
            .iter()
            .find(|decision| {
                is_merge_queue_recovery_decision(decision)
                    && decision.event_ids() == std::slice::from_ref(&event)
            })
            .cloned()
        {
            return self.reconcile_active_recovery(state, pr, &recovery, policy, herdr, now);
        }
        let recorded = state.planning().direct_reviews.get(&event);
        if recorded.is_some_and(|review| review.verdict_observed) {
            settle_pending_observed_review(state, pr, &event, now)?;
            return self.maybe_schedule_merge_queue_recovery(state, pr, &event, policy, herdr, now);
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
            self.reconcile_descendant_launch_review(state, pr, &event, policy, now)?;
            self.maybe_schedule_merge_queue_recovery(state, pr, &event, policy, herdr, now)?;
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
        self.reconcile_active_direct_review(
            state,
            pr,
            &event,
            &decision,
            &candidate.work_id,
            step,
            reviewer,
            requested,
            authorized_continuation,
            policy,
            herdr,
            now,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "verdict reconciliation joins observed verdict, attempt limits, continuation and merge queue recovery"
    )]
    fn reconcile_active_direct_review(
        &self,
        state: &mut MachineState,
        pr: &PullRequest,
        event: &EventId,
        decision: &DecisionRecord,
        work_id: &str,
        step: super::DirectReviewStep,
        reviewer: &str,
        requested: Option<bool>,
        authorized_continuation: bool,
        policy: &PlanPolicy,
        herdr: &HerdrSnapshot,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        let Ok(verdict) = self.observe_verdict(pr, reviewer) else {
            return Ok(());
        };
        let recovery_attempts = pr_recovery_attempts(state, &pr.key());
        let progress = state
            .planning_mut()
            .direct_reviews
            .entry(event.clone())
            .or_insert_with(|| DirectReview {
                reviewer: reviewer.to_owned(),
                attempts: 1,
                step_result: step.result,
                verdict_observed: false,
                recovery_attempts,
                continuation: None,
                stopped: None,
                disposition: None,
            });
        if verdict == ReviewVerdict::Published {
            finish_review(state, decision, event, work_id, now)?;
            return self.maybe_schedule_merge_queue_recovery(state, pr, event, policy, herdr, now);
        }
        let attempts = progress.attempts;
        let step_result = progress.step_result.clone();
        if verdict == ReviewVerdict::Missing
            && requested == Some(false)
            && is_delivered_direct_review(decision)
            && self.reconcile_approved_missing_verdict(
                state,
                pr,
                event,
                decision,
                work_id,
                &step_result,
                reviewer,
                policy,
                herdr,
                now,
            )?
        {
            return Ok(());
        }
        reconcile_missing_verdict(
            state,
            decision,
            work_id,
            requested,
            verdict,
            authorized_continuation,
            attempts,
            &step_result,
            step.limit,
            now,
        )
    }

    fn reconcile_descendant_launch_review(
        &self,
        state: &mut MachineState,
        pr: &PullRequest,
        event: &EventId,
        policy: &PlanPolicy,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        if policy
            .repositories
            .get(pr.repository())
            .is_none_or(|rule| rule.policy == agent_supervisor_planning::RepositoryPolicy::Observe)
        {
            return Ok(());
        }
        let work_id = format!("pr:{}", pr.key());
        let Some((decision_id, terminal_id)) = confirmed_review_binding(state, &work_id) else {
            return Ok(());
        };
        let Ok(launch_id) = DecisionId::parse(&decision_id) else {
            return Ok(());
        };
        let Some(launch_decision) = state.find_decision(&launch_id).cloned() else {
            return Ok(());
        };
        if !is_delivered_direct_review(&launch_decision) {
            return Ok(());
        }
        let [
            launch_event @ EventId::PullRequestHead {
                pr: launch_pr,
                head_sha: launch_head,
            },
        ] = launch_decision.event_ids()
        else {
            return Ok(());
        };
        if launch_pr != &pr.key() || launch_head == pr.head_sha() {
            return Ok(());
        }
        let is_recovery_launch = is_merge_queue_recovery_decision(&launch_decision);
        let Some(launch_review) = state
            .planning()
            .direct_reviews
            .get(launch_event)
            .filter(|review| {
                (!review.verdict_observed || is_recovery_launch) && review.stopped.is_none()
            })
            .cloned()
        else {
            return Ok(());
        };
        let bridge = CommandRunnerBridge(&self.commands);
        let Some((checkout, expected_branch)) =
            resolve_review_checkout(state, pr, &terminal_id, &bridge)
        else {
            return Ok(());
        };
        let git = JsonGitAdapter { commands: &bridge };
        let checkout_matches = git
            .repository_matches(&checkout, pr.forge(), pr.repository().as_str())
            .unwrap_or(false)
            && expected_branch.is_none_or(|branch| {
                git.current_branch(&checkout)
                    .is_ok_and(|current| current == branch)
            })
            && git
                .head_commit(&checkout)
                .is_ok_and(|head| &head == pr.head_sha())
            && git
                .is_ancestor(&checkout, launch_head.as_str(), pr.head_sha().as_str())
                .unwrap_or(false);
        if !checkout_matches {
            return Ok(());
        }
        let Some(reviewer) = human::review_account(pr, policy) else {
            return Ok(());
        };
        if !same_account(&launch_review.reviewer, reviewer) {
            return Ok(());
        }
        let Ok(ReviewVerdict::Published) = self.observe_verdict(pr, reviewer) else {
            return Ok(());
        };
        settle_descendant_review(state, &launch_decision, launch_event, event, &work_id, now)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "missing verdict handling joins request status, continuation, attempts and legacy recheck"
)]
fn reconcile_missing_verdict(
    state: &mut MachineState,
    decision: &DecisionRecord,
    work_id: &str,
    requested: Option<bool>,
    verdict: ReviewVerdict,
    authorized_continuation: bool,
    attempts: u8,
    step_result: &str,
    limit: u32,
    now: &Timestamp,
) -> Result<(), RunError> {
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
    let decision = if decision.status() == DecisionStatus::Handled {
        let Some(recheck) = recheck_legacy_review(state, decision, work_id, step_result, now)?
        else {
            return Ok(());
        };
        recheck
    } else {
        decision.clone()
    };
    reconcile_unresolved_verdict(
        state,
        &decision,
        verdict,
        authorized_continuation,
        attempts,
        limit,
        now,
    )
}

fn settle_pending_observed_review(
    state: &mut MachineState,
    pr: &PullRequest,
    event: &EventId,
    now: &Timestamp,
) -> Result<(), RunError> {
    let work_id = format!("pr:{}", pr.key());
    let pending: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision.kind().as_str() == human::REVIEW_REQUESTED
                && decision.status() == DecisionStatus::Pending
                && decision.event_ids() == std::slice::from_ref(event)
                && !human::is_stopped_direct_review(state, decision)
                && decision.delivery_channel() != Some(DeliveryChannel::Webhook)
                && decision.webhook_route().is_none()
        })
        .cloned()
        .collect();
    for decision in pending {
        finish_review(state, &decision, event, &work_id, now)?;
    }
    Ok(())
}

fn confirmed_review_binding(state: &MachineState, work_id: &str) -> Option<(String, String)> {
    if let Some(execution) = state.planning().executions.get(work_id) {
        return (execution.submitted && execution.verified && execution.is_completion_confirmed())
            .then(|| (execution.decision_id.clone(), execution.terminal_id.clone()));
    }
    state
        .planning()
        .session_cleanups
        .iter()
        .find_map(|(terminal, record)| {
            let retained = record.retained.as_ref()?;
            (!record.closed
                && record.work_id == work_id
                && retained
                    .completion
                    .as_ref()
                    .is_some_and(|completion| completion.confirmed))
            .then(|| (retained.decision_id.clone(), terminal.clone()))
        })
}

fn resolve_review_checkout(
    state: &MachineState,
    pr: &PullRequest,
    terminal_id: &str,
    bridge: &CommandRunnerBridge<'_>,
) -> Option<(String, Option<String>)> {
    if let Some(launch) = state
        .planning()
        .session_cleanups
        .get(terminal_id)
        .and_then(|record| record.launch.as_ref())
    {
        if launch.forge != pr.forge()
            || !launch
                .repository
                .as_str()
                .eq_ignore_ascii_case(pr.repository().as_str())
            || pr
                .source_branch()
                .is_some_and(|branch| branch.as_str() != launch.branch)
        {
            return None;
        }
        return Some((
            launch.checkout.to_string_lossy().into_owned(),
            Some(launch.branch.clone()),
        ));
    }
    let snapshot = HerdrCliAdapter { commands: bridge }.snapshot().ok()?;
    let checkout = herdr::workspace_checkout_for_terminal(&snapshot, terminal_id)?;
    Some((
        checkout.to_string_lossy().into_owned(),
        pr.source_branch().map(|branch| branch.as_str().to_owned()),
    ))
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
