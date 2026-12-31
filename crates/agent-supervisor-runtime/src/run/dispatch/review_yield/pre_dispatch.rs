use agent_supervisor_config::{ResolvedWorkflowConfig, ReviewYieldPolicy};
use agent_supervisor_domain::{EventId, Forge, NonEmptyText, PullRequest, Timestamp};
use agent_supervisor_forge::{
    WithdrawReviewOutcome,
    dispatch::{BitbucketDispatchAdapter, DispatchForgePort, GithubDispatchAdapter},
};
use agent_supervisor_planning::CandidateKind;
use agent_supervisor_store::store::{DecisionStatus, MachineState};

use super::{
    super::{CommandRunnerBridge, DispatchCommand, error, is_merge_queue_recovery_decision, scope},
    PreDispatchReviewCheck, ReviewYieldEvaluation, evaluate_live_snapshot_with_recovery,
    evaluate_pull_request,
};
use crate::{
    plan::PlanPolicy,
    run::{RunError, WakeupBatch, human},
};

pub(in crate::run::dispatch) fn pre_dispatch_check(
    forge: &dyn DispatchForgePort,
    pr: &PullRequest,
    reviewer: &str,
    yield_policy: ReviewYieldPolicy,
    config: &ResolvedWorkflowConfig,
    allow_approved_unassigned: bool,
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
    match evaluate_live_snapshot_with_recovery(reviewer, &live, allow_approved_unassigned) {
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
            if !allow_approved_unassigned
                && yield_policy.allows_withdrawal()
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

pub(in crate::run::dispatch) fn pre_dispatch_for_commands<C: DispatchCommand>(
    commands: &C,
    bkt_context: Option<&str>,
    pr: &PullRequest,
    reviewer: &str,
    resolved: &ResolvedWorkflowConfig,
    allow_approved_unassigned: bool,
) -> PreDispatchReviewCheck {
    if resolved.review_yield.is_disabled() {
        return PreDispatchReviewCheck::Proceed;
    }
    with_dispatch_forge(commands, bkt_context, pr.forge(), |forge| {
        pre_dispatch_check(
            forge,
            pr,
            reviewer,
            resolved.review_yield,
            resolved,
            allow_approved_unassigned,
        )
    })
}

pub(in crate::run::dispatch) fn check_engine_review_pre_dispatch<C: DispatchCommand>(
    commands: &C,
    bkt_context: Option<&str>,
    state: &mut MachineState,
    batch: &WakeupBatch,
    pr: &PullRequest,
    reviewer: &str,
    resolved: &ResolvedWorkflowConfig,
) -> Result<bool, RunError> {
    if resolved.review_yield.is_enabled() {
        let outcome =
            pre_dispatch_for_commands(commands, bkt_context, pr, reviewer, resolved, false);
        return apply_pre_dispatch_outcome(state, batch, outcome);
    }
    if resolved.exclude_destination_branches.is_empty() {
        return Ok(true);
    }
    let current = with_dispatch_forge(commands, bkt_context, pr.forge(), |forge| {
        forge.view_pull_request(pr.repository(), pr.number().get())
    })
    .map_err(error)?;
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

pub(in crate::run::dispatch) fn check_direct_review_pre_dispatch<C: DispatchCommand>(
    commands: &C,
    bkt_context: Option<&str>,
    state: &mut MachineState,
    batch: &WakeupBatch,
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
    let allow_approved_unassigned = batch
        .decisions
        .first()
        .is_some_and(is_merge_queue_recovery_decision);
    let outcome = pre_dispatch_for_commands(
        commands,
        bkt_context,
        pr,
        reviewer,
        resolved,
        allow_approved_unassigned,
    );
    apply_pre_dispatch_outcome(state, batch, outcome)
}

pub(in crate::run::dispatch) fn reconcile_pending_withdrawal<C: DispatchCommand>(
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
        pre_dispatch_for_commands(commands, bkt_context, pr, reviewer, resolved, false)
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

fn with_dispatch_forge<C: DispatchCommand, T>(
    commands: &C,
    bkt_context: Option<&str>,
    forge_kind: Forge,
    run: impl FnOnce(&dyn DispatchForgePort) -> T,
) -> T {
    let bridge = CommandRunnerBridge(commands);
    let github = GithubDispatchAdapter { commands: &bridge };
    let bitbucket = BitbucketDispatchAdapter {
        commands: &bridge,
        context: bkt_context,
    };
    let forge: &dyn DispatchForgePort = match forge_kind {
        Forge::Bitbucket => &bitbucket,
        Forge::Github | Forge::Gitlab => &github,
    };
    run(forge)
}

fn apply_pre_dispatch_outcome(
    state: &mut MachineState,
    batch: &WakeupBatch,
    outcome: PreDispatchReviewCheck,
) -> Result<bool, RunError> {
    match outcome {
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
