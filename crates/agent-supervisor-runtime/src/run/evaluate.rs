pub use agent_supervisor_domain::DegradedScopes;
use agent_supervisor_domain::find_ticket;
mod ci;
mod derive;
mod lifecycle;
mod pull_request;
mod ticket;

use ci::{evaluate_ci_failure, evaluate_ci_passed};
pub(super) use derive::{DecisionDerivation, derive_new_decisions};
pub(in crate::run) use lifecycle::{closed_pr_reason, closed_ticket_reason, closed_work_reason};
use pull_request::{
    evaluate_pr_approved, evaluate_pr_comment, evaluate_pr_task, evaluate_review_changes_requested,
};
use ticket::{
    evaluate_cleanup_revision_ambiguous, evaluate_finished_without_pr,
    evaluate_post_merge_validation, evaluate_ticket_comment, evaluate_ticket_update,
    is_terminal_ticket_state,
};

use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AgentStatus, PullRequest, PullRequestKey, PullRequestState,
};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::store::{DecisionRecord, MachineState};

pub const KIND_CI_FAILURE: &str = "ci_failure";
pub(crate) const KIND_CI_INTERVENTION: &str = "ci_intervention";
pub const KIND_CI_PASSED: &str = "ci_passed";
pub const KIND_REVIEW_CHANGES_REQUESTED: &str = "review_changes_requested";
pub const KIND_PR_APPROVED: &str = "pr_approved";
pub const KIND_PR_COMMENT: &str = "pr_comment";
pub const KIND_PR_TASK: &str = "pr_task";
pub const KIND_TICKET_COMMENT: &str = "ticket_comment";
pub const KIND_TICKET_UPDATE: &str = "ticket_update";
pub const KIND_POST_MERGE_VALIDATION: &str = "post_merge_validation";
pub(super) const KIND_ISSUE_START: &str = "issue_start";
pub const KIND_FINISHED_WITHOUT_PR: &str = "finished_without_pr";
pub const KIND_CLEANUP_REVISION_AMBIGUOUS: &str = "cleanup_revision_ambiguous";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReevaluationOutcome {
    Justified,
    DeferredDegraded,
    Obsolete { reason: String },
}

#[must_use]
pub fn evaluate_pending_decision(
    decision: &DecisionRecord,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    evaluate_decision_with_session(decision, refreshed_adapter, degraded, adapters, None)
}

#[must_use]
pub fn evaluate_pending_decision_with_herdr(
    decision: &DecisionRecord,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    state: &MachineState,
    herdr: &HerdrSnapshot,
) -> ReevaluationOutcome {
    let session_status = super::dispatch::bound_finished_without_pr_status(state, herdr, decision);
    evaluate_decision_with_session(
        decision,
        refreshed_adapter,
        degraded,
        state.adapters(),
        session_status,
    )
}

fn evaluate_decision_with_session(
    decision: &DecisionRecord,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
    session_status: Option<AgentStatus>,
) -> ReevaluationOutcome {
    if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR
        && session_status == Some(AgentStatus::Working)
    {
        return ReevaluationOutcome::Obsolete {
            reason: "Bound Herdr session resumed working".to_owned(),
        };
    }

    if decision
        .event_ids()
        .iter()
        .any(|event| degraded.covers_event(event, refreshed_adapter, adapters))
    {
        return ReevaluationOutcome::DeferredDegraded;
    }

    if let Some(reason) = closed_pr_reason(decision, refreshed_adapter, degraded, adapters) {
        return ReevaluationOutcome::Obsolete { reason };
    }

    if let Some(reason) = closed_ticket_reason(decision, refreshed_adapter, degraded, adapters) {
        return ReevaluationOutcome::Obsolete { reason };
    }

    match decision.kind().as_str() {
        KIND_CI_FAILURE | KIND_CI_INTERVENTION => {
            evaluate_ci_failure(decision.event_ids(), adapters)
        }
        KIND_CI_PASSED => evaluate_ci_passed(decision.event_ids(), adapters),
        KIND_REVIEW_CHANGES_REQUESTED => {
            evaluate_review_changes_requested(decision.event_ids(), adapters)
        }
        KIND_PR_APPROVED => evaluate_pr_approved(decision.event_ids(), adapters),
        KIND_PR_COMMENT => evaluate_pr_comment(decision.event_ids(), adapters),
        KIND_PR_TASK => evaluate_pr_task(decision.event_ids(), adapters),
        KIND_TICKET_COMMENT => evaluate_ticket_comment(decision.event_ids(), adapters),
        KIND_TICKET_UPDATE | KIND_ISSUE_START => {
            evaluate_ticket_update(decision.event_ids(), adapters)
        }
        KIND_POST_MERGE_VALIDATION => {
            evaluate_post_merge_validation(decision.event_ids(), degraded, adapters)
        }
        KIND_FINISHED_WITHOUT_PR => {
            evaluate_finished_without_pr(decision.event_ids(), degraded, adapters, session_status)
        }
        KIND_CLEANUP_REVISION_AMBIGUOUS => {
            evaluate_cleanup_revision_ambiguous(decision.event_ids(), degraded, adapters)
        }
        _ => ReevaluationOutcome::Justified,
    }
}

fn find_pr<'a>(
    adapters: &'a BTreeMap<AdapterId, AdapterResult>,
    key: &PullRequestKey,
) -> Option<&'a PullRequest> {
    adapters.values().find_map(|adapter| {
        if !adapter.adapter().supports_forge(key.forge()) {
            return None;
        }
        adapter.pull_requests().iter().find(|pr| {
            pr.forge() == key.forge()
                && pr.repository() == key.repository()
                && pr.number() == key.number()
        })
    })
}

fn require_open_pr<'a>(
    adapters: &'a BTreeMap<AdapterId, AdapterResult>,
    key: &PullRequestKey,
) -> Result<&'a PullRequest, ReevaluationOutcome> {
    find_pr(adapters, key)
        .filter(|pr| pr.state() == PullRequestState::Open)
        .ok_or_else(|| ReevaluationOutcome::Obsolete {
            reason: format!("pull request {key} is no longer open"),
        })
}
