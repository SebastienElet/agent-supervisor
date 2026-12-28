mod planning;
pub(in crate::run) use planning::annotate_planning_reviews;

use std::collections::BTreeSet;

use agent_supervisor_config::{ResolvedWorkflowConfig, ReviewYieldPolicy};
use agent_supervisor_domain::{EventId, Forge, NonEmptyText, PullRequest, Timestamp};
use agent_supervisor_forge::{
    WithdrawReviewOutcome,
    dispatch::{
        BitbucketDispatchAdapter, DispatchForgePort, DispatchReviewerAssignment,
        GithubDispatchAdapter, PullRequestReviewersSnapshot,
    },
};
use agent_supervisor_planning::CandidateKind;
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, MachineState};

use crate::{
    plan::PlanPolicy,
    run::{RunError, human},
};

use super::scope;

pub(in crate::run) const REVIEWER_OVERLAP_PREFIX: &str =
    "Another reviewer was assigned during an active review";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::run) enum ReviewYieldEvaluation {
    Disabled,
    Incomplete,
    NotAssigned,
    SoleReviewer,
    YieldToOthers {
        other_reviewers: Vec<String>,
        configured_withdraw_login: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::run::dispatch) enum PreDispatchReviewCheck {
    Proceed,
    SkipDeferred,
    Obsolete(String),
}

pub(in crate::run) fn same_account(first: &str, second: &str) -> bool {
    first
        .trim_matches(['{', '}'])
        .eq_ignore_ascii_case(second.trim_matches(['{', '}']))
}

pub(in crate::run) fn is_review_overlap_wait(decision: &DecisionRecord) -> bool {
    decision.kind().as_str() == human::REVIEW_REQUESTED
        && decision.status() == DecisionStatus::AwaitingHuman
        && decision
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .is_some_and(|reason| reason.as_str().starts_with(REVIEWER_OVERLAP_PREFIX))
}

pub(in crate::run) fn evaluate_pull_request(
    pr: &PullRequest,
    policy: &PlanPolicy,
) -> ReviewYieldEvaluation {
    if policy.review_yield(pr.repository()).is_disabled() {
        return ReviewYieldEvaluation::Disabled;
    }
    let Some(configured) = human::review_account(pr, policy) else {
        return ReviewYieldEvaluation::Incomplete;
    };
    if let Some(assignments) = pr.reviewer_assignments() {
        let mapped: Vec<DispatchReviewerAssignment> = assignments
            .iter()
            .map(|entry| DispatchReviewerAssignment {
                aliases: entry
                    .aliases
                    .iter()
                    .map(|alias| alias.as_str().to_owned())
                    .collect(),
                withdraw_login: entry.login.as_ref().map(|login| login.as_str().to_owned()),
            })
            .collect();
        return evaluate_assignments(configured, &mapped);
    }
    let Some(requested) = pr.requested_reviewers() else {
        return ReviewYieldEvaluation::Incomplete;
    };
    let mapped: Vec<DispatchReviewerAssignment> = requested
        .iter()
        .map(|actor| DispatchReviewerAssignment {
            aliases: vec![actor.as_str().to_owned()],
            withdraw_login: (pr.forge() == Forge::Github && actor.as_str().parse::<u64>().is_err())
                .then(|| actor.as_str().to_owned()),
        })
        .collect();
    evaluate_assignments(configured, &mapped)
}

pub(in crate::run::dispatch) fn evaluate_live_snapshot(
    configured: &str,
    snapshot: &PullRequestReviewersSnapshot,
) -> ReviewYieldEvaluation {
    let Some(reviewers) = snapshot.reviewers.as_deref() else {
        return ReviewYieldEvaluation::Incomplete;
    };
    evaluate_assignments(configured, reviewers)
}

fn evaluate_assignments(
    configured: &str,
    assignments: &[DispatchReviewerAssignment],
) -> ReviewYieldEvaluation {
    let mut configured_assigned = false;
    let mut configured_withdraw_login = None;
    let mut others = BTreeSet::new();
    for entry in assignments {
        if entry
            .aliases
            .iter()
            .any(|alias| same_account(alias, configured))
        {
            configured_assigned = true;
            if configured_withdraw_login.is_none() {
                configured_withdraw_login.clone_from(&entry.withdraw_login);
            }
        } else if let Some(label) = entry.aliases.first() {
            others.insert(label.clone());
        } else {
            return ReviewYieldEvaluation::Incomplete;
        }
    }
    if !configured_assigned {
        return ReviewYieldEvaluation::NotAssigned;
    }
    if others.is_empty() {
        return ReviewYieldEvaluation::SoleReviewer;
    }
    ReviewYieldEvaluation::YieldToOthers {
        other_reviewers: others.into_iter().collect(),
        configured_withdraw_login,
    }
}

pub(in crate::run) fn overlap_reason(other_reviewers: &[String]) -> String {
    format!(
        "{REVIEWER_OVERLAP_PREFIX} ({}); automated retries and submissions paused",
        other_reviewers.join(", ")
    )
}

pub(in crate::run::dispatch) fn pre_dispatch_check(
    forge: &dyn DispatchForgePort,
    pr: &PullRequest,
    reviewer: &str,
    yield_policy: ReviewYieldPolicy,
    config: &ResolvedWorkflowConfig,
) -> PreDispatchReviewCheck {
    if yield_policy.is_disabled() {
        return PreDispatchReviewCheck::Proceed;
    }
    let Ok(live) = forge.view_pull_request_reviewers(pr.repository(), pr.number().get()) else {
        return PreDispatchReviewCheck::SkipDeferred;
    };
    if !live.is_open
        || live.is_draft
        || live.head_ref_oid.as_deref() != Some(pr.head_sha().as_str())
        || !scope::allows_target(
            config,
            CandidateKind::Review,
            live.base_ref_name.as_deref(),
            live.author.as_deref(),
        )
    {
        return PreDispatchReviewCheck::SkipDeferred;
    }
    match evaluate_live_snapshot(reviewer, &live) {
        ReviewYieldEvaluation::Disabled | ReviewYieldEvaluation::SoleReviewer => {
            PreDispatchReviewCheck::Proceed
        }
        ReviewYieldEvaluation::NotAssigned => {
            PreDispatchReviewCheck::Obsolete("The review request is no longer current".to_owned())
        }
        ReviewYieldEvaluation::Incomplete => PreDispatchReviewCheck::SkipDeferred,
        ReviewYieldEvaluation::YieldToOthers {
            other_reviewers,
            configured_withdraw_login,
        } => {
            if yield_policy.allows_withdrawal()
                && let Some(login) = configured_withdraw_login
                    .as_deref()
                    .or_else(|| (reviewer.parse::<u64>().is_err()).then_some(reviewer))
                && matches!(
                    forge.withdraw_review_request(pr.repository(), pr.number().get(), login),
                    Ok(WithdrawReviewOutcome::Withdrawn)
                )
            {
                return PreDispatchReviewCheck::Obsolete(format!(
                    "Yielded review to other assigned reviewer(s) ({}) and withdrew configured review request",
                    other_reviewers.join(", ")
                ));
            }
            PreDispatchReviewCheck::SkipDeferred
        }
    }
}

pub(in crate::run) fn is_blocked_by_yield_policy(
    state: &MachineState,
    decision: &DecisionRecord,
    policy: &PlanPolicy,
) -> bool {
    if decision.kind().as_str() != human::REVIEW_REQUESTED {
        return false;
    }
    let Some(pr) = super::ci::decision_pull_request(decision, state) else {
        return false;
    };
    matches!(
        evaluate_pull_request(pr, policy),
        ReviewYieldEvaluation::YieldToOthers { .. } | ReviewYieldEvaluation::Incomplete
    )
}

pub(in crate::run::dispatch) fn park_in_flight_overlap(
    state: &mut MachineState,
    decision: &DecisionRecord,
    pr: &PullRequest,
    policy: &PlanPolicy,
    now: &agent_supervisor_domain::Timestamp,
) -> Result<bool, RunError> {
    if is_review_overlap_wait(decision) {
        return Ok(true);
    }
    let ReviewYieldEvaluation::YieldToOthers {
        other_reviewers, ..
    } = evaluate_pull_request(pr, policy)
    else {
        return Ok(false);
    };
    let reason =
        NonEmptyText::parse(overlap_reason(&other_reviewers)).map_err(RunError::Validation)?;
    state
        .await_decision_human(decision.id(), now.clone(), reason)
        .map_err(RunError::Store)?;
    Ok(true)
}

pub(in crate::run::dispatch) fn pre_dispatch_for_commands<C: super::DispatchCommand>(
    commands: &C,
    bkt_context: Option<&str>,
    pr: &PullRequest,
    reviewer: &str,
    resolved: &ResolvedWorkflowConfig,
) -> PreDispatchReviewCheck {
    if resolved.review_yield.is_disabled() {
        return PreDispatchReviewCheck::Proceed;
    }
    let bridge = super::CommandRunnerBridge(commands);
    let github = GithubDispatchAdapter { commands: &bridge };
    let bitbucket = BitbucketDispatchAdapter {
        commands: &bridge,
        context: bkt_context,
    };
    let forge: &dyn DispatchForgePort = match pr.forge() {
        Forge::Bitbucket => &bitbucket,
        Forge::Github | Forge::Gitlab => &github,
    };
    pre_dispatch_check(forge, pr, reviewer, resolved.review_yield, resolved)
}

pub(in crate::run::dispatch) fn check_engine_review_pre_dispatch<C: super::DispatchCommand>(
    commands: &C,
    bkt_context: Option<&str>,
    state: &mut MachineState,
    batch: &crate::run::WakeupBatch,
    pr: &PullRequest,
    reviewer: &str,
    resolved: &ResolvedWorkflowConfig,
) -> Result<bool, RunError> {
    if resolved.review_yield.is_enabled() {
        return match pre_dispatch_for_commands(commands, bkt_context, pr, reviewer, resolved) {
            PreDispatchReviewCheck::Proceed => Ok(true),
            PreDispatchReviewCheck::SkipDeferred => Ok(false),
            PreDispatchReviewCheck::Obsolete(reason) => {
                if let Some(decision) = batch.decisions.first()
                    && state.active_decision(decision.id()).is_some()
                {
                    state
                        .mark_decision_obsolete(
                            decision.id(),
                            batch.evaluated_at.clone(),
                            NonEmptyText::parse(reason).map_err(RunError::Validation)?,
                        )
                        .map_err(RunError::Store)?;
                }
                Ok(false)
            }
        };
    }
    if resolved.exclude_destination_branches.is_empty() {
        return Ok(true);
    }
    let bridge = super::CommandRunnerBridge(commands);
    let github = GithubDispatchAdapter { commands: &bridge };
    let bitbucket = BitbucketDispatchAdapter {
        commands: &bridge,
        context: bkt_context,
    };
    let forge: &dyn DispatchForgePort = match pr.forge() {
        Forge::Bitbucket => &bitbucket,
        Forge::Github | Forge::Gitlab => &github,
    };
    let current = forge
        .view_pull_request(pr.repository(), pr.number().get())
        .map_err(super::error)?;
    Ok(
        current.head_ref_oid.as_deref() == Some(pr.head_sha().as_str())
            && scope::allows_target(
                resolved,
                CandidateKind::Review,
                current.base_ref_name.as_deref(),
                None,
            ),
    )
}

pub(in crate::run::dispatch) fn check_direct_review_pre_dispatch<C: super::DispatchCommand>(
    commands: &C,
    bkt_context: Option<&str>,
    state: &mut MachineState,
    batch: &crate::run::WakeupBatch,
    pr: &PullRequest,
    reviewer: &str,
    policy: &PlanPolicy,
) -> Result<bool, RunError> {
    let Some(resolved) = policy
        .workflow_resolutions
        .get(pr.repository())
        .map(|entry| &entry.resolved)
    else {
        return Ok(true);
    };
    match pre_dispatch_for_commands(commands, bkt_context, pr, reviewer, resolved) {
        PreDispatchReviewCheck::Proceed => Ok(true),
        PreDispatchReviewCheck::SkipDeferred => Ok(false),
        PreDispatchReviewCheck::Obsolete(reason) => {
            if let Some(decision) = batch.decisions.first()
                && state.active_decision(decision.id()).is_some()
            {
                state
                    .mark_decision_obsolete(
                        decision.id(),
                        batch.evaluated_at.clone(),
                        NonEmptyText::parse(reason).map_err(RunError::Validation)?,
                    )
                    .map_err(RunError::Store)?;
            }
            Ok(false)
        }
    }
}

pub(in crate::run::dispatch) fn reconcile_pending_withdrawal<C: super::DispatchCommand>(
    commands: &C,
    bkt_context: Option<&str>,
    state: &mut MachineState,
    pr: &PullRequest,
    event: &EventId,
    policy: &PlanPolicy,
    now: &Timestamp,
) -> Result<bool, RunError> {
    let Some(resolved) = policy
        .workflow_resolutions
        .get(pr.repository())
        .map(|entry| &entry.resolved)
    else {
        return Ok(false);
    };
    if !resolved.review_yield.allows_withdrawal()
        || !matches!(
            evaluate_pull_request(pr, policy),
            ReviewYieldEvaluation::YieldToOthers { .. }
        )
    {
        return Ok(false);
    }
    let Some(pending) = state
        .decisions()
        .iter()
        .find(|decision| {
            decision.kind().as_str() == human::REVIEW_REQUESTED
                && decision.status() == DecisionStatus::Pending
                && decision.event_ids() == std::slice::from_ref(event)
        })
        .cloned()
    else {
        return Ok(false);
    };
    let Some(reviewer) = human::review_account(pr, policy) else {
        return Ok(false);
    };
    if let PreDispatchReviewCheck::Obsolete(reason) =
        pre_dispatch_for_commands(commands, bkt_context, pr, reviewer, resolved)
    {
        state
            .mark_decision_obsolete(
                pending.id(),
                now.clone(),
                NonEmptyText::parse(reason).map_err(RunError::Validation)?,
            )
            .map_err(RunError::Store)?;
        return Ok(true);
    }
    Ok(false)
}
