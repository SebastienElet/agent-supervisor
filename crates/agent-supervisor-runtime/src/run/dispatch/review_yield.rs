mod planning;
mod pre_dispatch;

pub(in crate::run) use planning::annotate_planning_reviews;
pub(in crate::run::dispatch) use pre_dispatch::{
    check_direct_review_pre_dispatch, check_engine_review_pre_dispatch,
    reconcile_pending_withdrawal,
};

use std::collections::BTreeSet;

use agent_supervisor_domain::{Forge, NonEmptyText, PullRequest};
use agent_supervisor_forge::dispatch::{DispatchReviewerAssignment, PullRequestReviewersSnapshot};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, MachineState};

use crate::{
    plan::PlanPolicy,
    run::{RunError, human},
};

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
    evaluate_pull_request_with_recovery(pr, policy, false)
}

pub(in crate::run) fn evaluate_pull_request_with_recovery(
    pr: &PullRequest,
    policy: &PlanPolicy,
    allow_approved_unassigned: bool,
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
        return evaluate_assignments(configured, &mapped, allow_approved_unassigned);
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
    evaluate_assignments(configured, &mapped, allow_approved_unassigned)
}

pub(in crate::run::dispatch) fn evaluate_live_snapshot_with_recovery(
    configured: &str,
    snapshot: &PullRequestReviewersSnapshot,
    allow_approved_unassigned: bool,
) -> ReviewYieldEvaluation {
    let Some(reviewers) = snapshot.reviewers.as_deref() else {
        return ReviewYieldEvaluation::Incomplete;
    };
    evaluate_assignments(configured, reviewers, allow_approved_unassigned)
}

fn evaluate_assignments(
    configured: &str,
    assignments: &[DispatchReviewerAssignment],
    allow_approved_unassigned: bool,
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
    if !others.is_empty() && (configured_assigned || allow_approved_unassigned) {
        return ReviewYieldEvaluation::YieldToOthers {
            other_reviewers: others.into_iter().collect(),
            configured_withdraw_login,
        };
    }
    if !configured_assigned && !allow_approved_unassigned {
        return ReviewYieldEvaluation::NotAssigned;
    }
    ReviewYieldEvaluation::SoleReviewer
}

pub(in crate::run) fn overlap_reason(other_reviewers: &[String]) -> String {
    format!(
        "{REVIEWER_OVERLAP_PREFIX} ({}); automated retries and submissions paused",
        other_reviewers.join(", ")
    )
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
    let is_recovery = super::is_merge_queue_recovery_decision(decision);
    matches!(
        evaluate_pull_request_with_recovery(pr, policy, is_recovery),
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
    park_in_flight_overlap_with_recovery(state, decision, pr, policy, now, false)
}

pub(in crate::run::dispatch) fn park_in_flight_overlap_with_recovery(
    state: &mut MachineState,
    decision: &DecisionRecord,
    pr: &PullRequest,
    policy: &PlanPolicy,
    now: &agent_supervisor_domain::Timestamp,
    allow_approved_unassigned: bool,
) -> Result<bool, RunError> {
    if is_review_overlap_wait(decision) {
        return Ok(true);
    }
    let ReviewYieldEvaluation::YieldToOthers {
        other_reviewers, ..
    } = evaluate_pull_request_with_recovery(pr, policy, allow_approved_unassigned)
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
