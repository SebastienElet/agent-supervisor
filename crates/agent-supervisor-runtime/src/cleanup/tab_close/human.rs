use std::collections::BTreeSet;

use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState,
};

use crate::run::RunError;

pub(super) fn has_unpreserved_human_decision(
    state: &MachineState,
    work_id: &str,
    decision_id: &str,
    terminal_id: &str,
) -> bool {
    let origin = DecisionId::parse(decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id));
    let origin_work_keys: BTreeSet<String> = origin
        .into_iter()
        .flat_map(|decision| decision.event_ids().iter().map(crate::control::work_key))
        .collect();

    if let Some(origin_record) = origin
        && let Some(question) = origin_record
            .human_context()
            .and_then(|ctx| ctx.question.as_ref())
    {
        let surfaced = state
            .decisions()
            .iter()
            .chain(state.history())
            .any(|decision| {
                decision.kind().as_str() == "agent_question"
                    && decision.event_ids() == origin_record.event_ids()
                    && decision
                        .human_context()
                        .and_then(|ctx| ctx.question.as_ref())
                        == Some(question)
            });
        if !surfaced {
            return true;
        }
    }

    state.decisions().iter().any(|decision| {
        if !decision_relates_to_session(
            decision,
            work_id,
            decision_id,
            terminal_id,
            &origin_work_keys,
        ) {
            return false;
        }
        let is_human = decision.is_operator_notification()
            || decision.status() == DecisionStatus::AwaitingHuman
            || decision
                .human_context()
                .and_then(|ctx| ctx.question.as_ref())
                .is_some();
        is_human && !is_preserved_without_pane(decision, decision_id)
    })
}

fn decision_relates_to_session(
    decision: &DecisionRecord,
    work_id: &str,
    decision_id: &str,
    terminal_id: &str,
    origin_work_keys: &BTreeSet<String>,
) -> bool {
    decision.id().as_str() == decision_id
        || decision
            .human_context()
            .is_some_and(|ctx| ctx.work_id.as_str() == work_id)
        || decision.event_ids().iter().any(|event| {
            matches!(event, EventId::Herdr { terminal_id: tid, .. } if tid.as_str() == terminal_id)
                || origin_work_keys.contains(&crate::control::work_key(event))
        })
}

fn is_preserved_without_pane(decision: &DecisionRecord, origin_decision_id: &str) -> bool {
    decision.id().as_str() != origin_decision_id
        && !matches!(
            decision.kind().as_str(),
            "declared_blocked" | "finished_without_pr" | "dispatch_start_unverified"
        )
        && !decision
            .event_ids()
            .iter()
            .any(|event| matches!(event, EventId::Herdr { .. }))
        && decision
            .human_context()
            .is_some_and(|ctx| ctx.question.is_some())
}

pub(super) fn finalize_closed_session(
    state: &mut MachineState,
    work_id: &str,
    decision_id: &str,
    terminal_id: &str,
    now: &Timestamp,
) -> Result<(), RunError> {
    if let Ok(id) = DecisionId::parse(decision_id)
        && let Some(origin) = state.active_decision(&id).cloned()
    {
        let note = NonEmptyText::parse("Workflow session completed and workspace closed")
            .map_err(RunError::Validation)?;
        match (origin.delivery_channel(), origin.status()) {
            (Some(DeliveryChannel::Webhook), DecisionStatus::Sent | DecisionStatus::Claimed) => {
                state
                    .mark_decision_handled(&id, now.clone(), origin.last_claim_number(), Some(note))
                    .map_err(RunError::Store)?;
            }
            (
                Some(DeliveryChannel::Direct) | None,
                DecisionStatus::Pending | DecisionStatus::Sent,
            ) => {
                state
                    .mark_direct_decision_completed(&id, now.clone(), note)
                    .map_err(RunError::Store)?;
            }
            (
                Some(DeliveryChannel::Webhook),
                DecisionStatus::Pending
                | DecisionStatus::AwaitingHuman
                | DecisionStatus::Handled
                | DecisionStatus::Obsolete,
            )
            | (
                Some(DeliveryChannel::Direct) | None,
                DecisionStatus::Claimed
                | DecisionStatus::AwaitingHuman
                | DecisionStatus::Handled
                | DecisionStatus::Obsolete,
            ) => {}
        }
    }
    if state
        .planning()
        .executions
        .get(work_id)
        .is_some_and(|execution| execution.terminal_id == terminal_id)
    {
        state.planning_mut().executions.remove(work_id);
    }
    Ok(())
}
