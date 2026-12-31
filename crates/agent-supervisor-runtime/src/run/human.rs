mod agent_output;
mod questions;
mod reconcile;
mod reviews;
mod upgrade;
mod wait_question;

pub(crate) use agent_output::redact_question;
pub(super) use agent_output::{backfill_manual_blocked_questions, linked_agent, observe_questions};
pub(super) use questions::{
    auto_resolve_dependency_wait_questions, is_known_prerequisite_wait_question,
    retire_answered_ticket_questions, should_auto_resolve_wait_question, surface_questions,
    work_has_ended,
};
pub(super) use reconcile::{is_inactive_pr_decision, reconcile, terminal_linear_stall};
pub(crate) use reviews::{REVIEW_REQUESTED, review_withdrawal_verified, same_actor};
pub(super) use reviews::{
    awaits_review, is_stopped_direct_review, requested_reviews, resume_parked_reviews,
    review_account, review_is_justified,
};
pub(super) use upgrade::retire_legacy_ticket_decisions;

use agent_supervisor_domain::{AdapterId, EventId, EventSubject, NonEmptyText, find_ticket};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, HumanDecisionContext, MachineState,
};

use super::{KIND_FINISHED_WITHOUT_PR, PassInputs, RunError};

pub(super) fn enrich_new_notifications(
    state: &mut MachineState,
    inputs: &PassInputs,
) -> Result<(), RunError> {
    let contexts = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision.is_operator_notification() && decision.human_context().is_none()
        })
        .map(|decision| Ok((decision.id().clone(), context_for(state, inputs, decision)?)))
        .collect::<Result<Vec<_>, RunError>>()?;
    for (id, context) in contexts {
        state
            .set_decision_human_context(&id, context)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

fn context_for(
    state: &MachineState,
    inputs: &PassInputs,
    decision: &DecisionRecord,
) -> Result<HumanDecisionContext, RunError> {
    let bound = state.planning().executions.iter().find(|(work, execution)| {
        if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR {
            super::dispatch::matches_finished_without_pr_alert(state, work, execution, decision)
        } else {
            decision.event_ids().iter().any(|event| matches!(
                event, EventId::Herdr { terminal_id, .. } if terminal_id.as_str() == execution.terminal_id
            ))
        }
    });
    let (question, explicit) = decision
        .human_context()
        .filter(|context| context.question.is_some())
        .map(|context| (context.question.clone(), context.explicit))
        .or_else(|| {
            bound
                .and_then(|(_, execution)| DecisionId::parse(&execution.decision_id).ok())
                .and_then(|id| state.find_decision(&id))
                .and_then(DecisionRecord::human_context)
                .filter(|context| context.explicit && context.question.is_some())
                .map(|context| (context.question.clone(), context.explicit))
        })
        .unwrap_or((None, false));
    let work_id = decision
        .event_ids()
        .iter()
        .find_map(|event| event.pull_request().map(ToString::to_string))
        .or_else(|| bound.map(|(work, _)| work.clone()))
        .or_else(|| {
            decision
                .human_context()
                .map(|context| context.work_id.to_string())
        })
        .or_else(|| {
            decision
                .event_ids()
                .iter()
                .find_map(|event| work_from_event(state, inputs, event))
        })
        .ok_or(RunError::InvalidConfig {
            reason: "human decision lacks a work identity",
        })?;
    Ok(HumanDecisionContext {
        work_id: text(work_id)?,
        question,
        explicit,
    })
}

fn work_from_event(state: &MachineState, inputs: &PassInputs, event: &EventId) -> Option<String> {
    match event.subject() {
        EventSubject::Ticket { tracker, ticket_id } => {
            find_ticket(state.adapters(), tracker, ticket_id)
                .map(|ticket| ticket.key().to_string())
                .or_else(|| {
                    [AdapterId::Github, AdapterId::Gitlab, AdapterId::Linear]
                        .into_iter()
                        .find_map(|adapter| {
                            state
                                .adapter_memory(adapter)?
                                .events
                                .get(event)?
                                .as_ref()
                                .map(ToString::to_string)
                        })
                })
                .or_else(|| Some(format!("{tracker}:{ticket_id}")))
        }
        EventSubject::Herdr { terminal_id, .. } => inputs
            .herdr_snapshot
            .agents()
            .iter()
            .find(|agent| agent.terminal_id() == terminal_id)
            .and_then(|agent| agent.issue_key())
            .map(ToString::to_string)
            .or_else(|| Some(format!("session:{terminal_id}"))),
        EventSubject::PullRequest(_) => None,
    }
}

pub(super) fn blocks_ticket_restart(
    state: &MachineState,
    decision: &DecisionRecord,
    work: &str,
    event: &EventId,
    terminal: Option<&str>,
) -> bool {
    let explicit_question = decision
        .human_context()
        .is_some_and(|context| context.explicit && context.question.is_some());
    let routine_alert = matches!(
        decision.kind().as_str(),
        "finished_without_pr" | "review_requested" | "ci_intervention"
    );
    let active_missing_pr_incident = decision.kind().as_str() == "finished_without_pr"
        && decision.status().is_active()
        && decision.event_ids().contains(event);
    let blocking = active_missing_pr_incident
        || decision.status() == DecisionStatus::AwaitingHuman
            && (!routine_alert || explicit_question)
        || decision.status().is_active() && explicit_question;
    blocking && (
        decision.human_context().is_some_and(|context| context.work_id.as_str() == work)
        || decision.event_ids().iter().any(|other|
            crate::control::work_key(other) == crate::control::work_key(event)
                || matches!(other, EventId::Herdr { terminal_id, .. } if terminal == Some(terminal_id.as_str()))
                || other.pull_request().is_some_and(|pr| super::planning::pr_work_id(&pr.to_string(), state) == work))
    )
}

fn text(message: impl Into<String>) -> Result<NonEmptyText, RunError> {
    NonEmptyText::parse(message).map_err(RunError::Validation)
}
