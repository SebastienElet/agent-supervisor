mod reconcile;

use agent_supervisor_domain::{
    AgentStatus, EventId, NonEmptyText, PullRequest, PullRequestKey, PullRequestState, Timestamp,
};
use agent_supervisor_forge::dispatch::ApprovedMergeQueueState;
use agent_supervisor_planning::{CandidateKind, RepositoryPolicy};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    planning::DirectReview,
    store::{DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState},
};

use super::{
    super::scope, DirectReviewStep, direct_step, has_final_reason, note, park_review, same_account,
};
use crate::{
    plan::PlanPolicy,
    run::{RunError, hashed_decision_id, human, planning},
};

pub(in crate::run) const MERGE_QUEUE_RECOVERY_PREFIX: &str = "review-recovery-";
const MERGE_QUEUE_LIMIT_PREFIX: &str = "review-recovery-limit-";
pub(super) const MAX_RECOVERY_ATTEMPTS: u8 = 2;
pub(super) const MERGE_QUEUE_RECOVERY_LIMIT: &str =
    "Approved pull request remains open outside the merge queue after the recovery attempt limit";
const MAX_RECOVERY_SEQUENCE: u32 = 128;

pub(in crate::run) fn is_merge_queue_recovery_decision(decision: &DecisionRecord) -> bool {
    decision.kind().as_str() == human::REVIEW_REQUESTED
        && (decision
            .id()
            .as_str()
            .starts_with(MERGE_QUEUE_RECOVERY_PREFIX)
            || decision.id().as_str().starts_with(MERGE_QUEUE_LIMIT_PREFIX))
}

pub(super) fn is_merge_queue_limit_wait(decision: &DecisionRecord) -> bool {
    decision.kind().as_str() == human::REVIEW_REQUESTED
        && decision.status() == DecisionStatus::AwaitingHuman
        && has_final_reason(decision, &[MERGE_QUEUE_RECOVERY_LIMIT])
}

pub(super) fn pr_recovery_attempts(state: &MachineState, pr: &PullRequestKey) -> u8 {
    state
        .planning()
        .direct_reviews
        .iter()
        .filter(|(event, _)| event.pull_request() == Some(pr))
        .map(|(_, review)| review.recovery_attempts)
        .max()
        .unwrap_or(0)
}

pub(super) fn has_stopped_or_disposed_review(state: &MachineState, pr: &PullRequestKey) -> bool {
    state
        .planning()
        .direct_reviews
        .iter()
        .any(|(event, review)| {
            event.pull_request() == Some(pr)
                && (review.stopped.is_some() || review.disposition.is_some())
        })
}

pub(super) fn supervisor_review_for_pr<'a>(
    state: &'a MachineState,
    pr: &PullRequestKey,
    current_event: &EventId,
) -> Option<&'a DirectReview> {
    if has_stopped_or_disposed_review(state, pr) {
        return None;
    }
    if let Some(current) = state
        .planning()
        .direct_reviews
        .get(current_event)
        .filter(|review| review.attempts > 0)
    {
        return Some(current);
    }
    state
        .planning()
        .direct_reviews
        .iter()
        .filter(|(event, review)| event.pull_request() == Some(pr) && review.attempts > 0)
        .map(|(_, review)| review)
        .next_back()
}

pub(in crate::run) fn is_merge_queue_recovery_eligible(
    state: &MachineState,
    pr: &PullRequest,
    policy: &PlanPolicy,
) -> bool {
    if pr.state() != PullRequestState::Open || pr.is_draft() {
        return false;
    }
    if !policy_allows_direct_review_recovery(pr, policy) {
        return false;
    }
    let Some(reviewer) = human::review_account(pr, policy) else {
        return false;
    };
    if same_account(pr.author().as_str(), reviewer) {
        return false;
    }
    let event = pr.head_event_id();
    let Some(recorded) = supervisor_review_for_pr(state, &pr.key(), &event) else {
        return false;
    };
    same_account(&recorded.reviewer, reviewer)
        && pr_recovery_attempts(state, &pr.key()) < MAX_RECOVERY_ATTEMPTS
}

fn policy_allows_direct_review_recovery(pr: &PullRequest, policy: &PlanPolicy) -> bool {
    let repo = pr.repository();
    if policy
        .repositories
        .get(repo)
        .is_none_or(|rule| rule.policy == RepositoryPolicy::Observe)
    {
        return false;
    }
    let Some(resolution) = policy.workflow_resolutions.get(repo) else {
        return false;
    };
    if resolution.resolved.review.is_some() {
        return false;
    }
    matches!(
        scope::target_scope(
            &resolution.resolved,
            CandidateKind::Review,
            pr.destination_branch().map(NonEmptyText::as_str),
            Some(pr.author().as_str()),
        ),
        scope::PrScopeOutcome::Allowed
    )
}

fn live_target_allowed(
    pr: &PullRequest,
    live: &ApprovedMergeQueueState,
    policy: &PlanPolicy,
) -> bool {
    policy
        .workflow_resolutions
        .get(pr.repository())
        .is_some_and(|resolution| {
            scope::allows_target(
                &resolution.resolved,
                CandidateKind::Review,
                live.base_ref_name
                    .as_deref()
                    .or_else(|| pr.destination_branch().map(NonEmptyText::as_str)),
                live.author
                    .as_deref()
                    .or_else(|| Some(pr.author().as_str())),
            )
        })
}

fn matches_pr_or_work(
    decision: &DecisionRecord,
    pr: &PullRequestKey,
    work_id: &str,
    pr_work_key: &str,
) -> bool {
    decision
        .event_ids()
        .iter()
        .any(|event| event.pull_request() == Some(pr))
        || decision.human_context().is_some_and(|ctx| {
            ctx.work_id.as_str() == work_id || ctx.work_id.as_str() == pr_work_key
        })
}

fn has_unanswered_human_question(
    state: &MachineState,
    pr: &PullRequest,
    work_id: &str,
    ignore_decision: Option<&DecisionId>,
) -> bool {
    let key = pr.key();
    let pr_work_key = format!("pr:{key}");
    state.decisions().iter().any(|decision| {
        if ignore_decision.is_some_and(|ignored| decision.id() == ignored) {
            return false;
        }
        if !matches_pr_or_work(decision, &key, work_id, &pr_work_key) {
            return false;
        }
        matches!(
            decision.kind().as_str(),
            "agent_question"
                | crate::run::KIND_DECLARED_BLOCKED
                | crate::run::KIND_FINISHED_WITHOUT_PR
        ) || decision
            .human_context()
            .is_some_and(|ctx| ctx.question.is_some())
            || decision.status() == DecisionStatus::AwaitingHuman
    })
}

fn has_active_review_session(
    state: &MachineState,
    pr: &PullRequest,
    work_id: &str,
    herdr: &HerdrSnapshot,
) -> bool {
    if herdr.has_unresolved_workspaces() {
        return true;
    }
    let key = pr.key();
    let pr_work_key = format!("pr:{key}");
    let works = [work_id, pr_work_key.as_str()];
    if state.decisions().iter().any(|decision| {
        decision.kind().as_str() == human::REVIEW_REQUESTED
            && decision
                .event_ids()
                .iter()
                .any(|event| event.pull_request() == Some(&key))
            && decision.has_unverified_direct_submission()
    }) {
        return true;
    }
    for work in works {
        if herdr
            .active_issue_sessions()
            .iter()
            .any(|active| active.as_str() == work)
        {
            return true;
        }
        if let Some(execution) = state.planning().executions.get(work) {
            if !execution.is_completion_confirmed() {
                return true;
            }
            if herdr.agents().iter().any(|agent| {
                agent.terminal_id().as_str() == execution.terminal_id
                    && matches!(
                        agent.status(),
                        AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown
                    )
            }) {
                return true;
            }
        }
        if herdr.agents().iter().any(|agent| {
            agent
                .issue_key()
                .is_some_and(|issue| issue.as_str() == work)
                && matches!(
                    agent.status(),
                    AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown
                )
        }) {
            return true;
        }
    }
    false
}

fn ensure_recovery_direct_review(
    state: &mut MachineState,
    event: &EventId,
    reviewer: &str,
    step_result: &str,
    used: u8,
) {
    let entry = state
        .planning_mut()
        .direct_reviews
        .entry(event.clone())
        .or_insert_with(|| DirectReview {
            reviewer: reviewer.to_owned(),
            attempts: 1,
            step_result: step_result.to_owned(),
            verdict_observed: false,
            recovery_attempts: used,
            continuation: None,
            stopped: None,
            disposition: None,
        });
    step_result.clone_into(&mut entry.step_result);
    entry.recovery_attempts = entry.recovery_attempts.max(used);
}

fn schedule_recovery_decision(
    state: &mut MachineState,
    event: &EventId,
    work_id: &str,
    step_result: &str,
    now: &Timestamp,
) -> Result<(), RunError> {
    let kind = DecisionKind::parse(human::REVIEW_REQUESTED).map_err(RunError::Store)?;
    for seq in 1..=MAX_RECOVERY_SEQUENCE {
        let id = hashed_decision_id(
            MERGE_QUEUE_RECOVERY_PREFIX,
            format!("{event}\0{seq}").as_bytes(),
        )?;
        if state.find_decision(&id).is_none() {
            let decision = DecisionRecord::new_pending(
                id,
                kind,
                vec![event.clone()],
                note("Approved pull request left open outside the merge queue")?,
                now.clone(),
            )
            .map_err(RunError::Store)?;
            state
                .insert_pending_decision(decision)
                .map_err(RunError::Store)?;
            if let Some(results) = state.planning_mut().step_results.get_mut(work_id) {
                results.remove(step_result);
            }
            return Ok(());
        }
    }
    Ok(())
}

fn park_recovery_limit_decision(
    state: &mut MachineState,
    event: &EventId,
    used: u8,
    now: &Timestamp,
) -> Result<(), RunError> {
    let id = hashed_decision_id(
        MERGE_QUEUE_LIMIT_PREFIX,
        format!("{event}\0{used}").as_bytes(),
    )?;
    if state.find_decision(&id).is_some() {
        return Ok(());
    }
    let kind = DecisionKind::parse(human::REVIEW_REQUESTED).map_err(RunError::Store)?;
    let decision = DecisionRecord::new_pending(
        id,
        kind,
        vec![event.clone()],
        note("Approved pull request left open outside the merge queue")?,
        now.clone(),
    )
    .map_err(RunError::Store)?;
    state
        .insert_pending_decision(decision.clone())
        .map_err(RunError::Store)?;
    park_review(state, &decision, now, MERGE_QUEUE_RECOVERY_LIMIT)
}

fn resolve_review_step_for_pr(
    state: &MachineState,
    event: &EventId,
    policy: &PlanPolicy,
    herdr: &HerdrSnapshot,
    now: &Timestamp,
) -> Option<(String, DirectReviewStep)> {
    let kind = DecisionKind::parse(human::REVIEW_REQUESTED).ok()?;
    let id = hashed_decision_id(
        MERGE_QUEUE_RECOVERY_PREFIX,
        format!("{event}\0probe").as_bytes(),
    )
    .ok()?;
    let probe = DecisionRecord::new_pending(
        id,
        kind,
        vec![event.clone()],
        note("Approved pull request left open outside the merge queue").ok()?,
        now.clone(),
    )
    .ok()?;
    let candidate = planning::decision_candidate(&probe, state, herdr)?;
    let step = direct_step(state, policy, &candidate, &probe)?;
    Some((candidate.work_id, step))
}
