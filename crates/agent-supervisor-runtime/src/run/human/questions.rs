use std::fmt::Write as _;

use agent_supervisor_domain::{
    AdapterId, EventId, NonEmptyText, PartialErrorScope, Tracker, sha256,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, StatePaths,
};

use crate::{
    plan::PlanPolicy,
    run::{PassInputs, RunError},
};

pub(super) const AGENT_QUESTION: &str = "agent_question";

pub(in crate::run) fn surface_questions(
    state: &mut MachineState,
    inputs: &PassInputs,
    paths: &StatePaths,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let mut pending = Vec::new();
    for (work, execution) in &state.planning().executions {
        if !execution.verified || !execution.submitted {
            continue;
        }
        let Some(origin) = DecisionId::parse(&execution.decision_id)
            .ok()
            .and_then(|id| state.find_decision(&id))
        else {
            continue;
        };
        let Some(context) = origin
            .human_context()
            .filter(|context| context.question.is_some())
        else {
            continue;
        };
        if origin
            .event_ids()
            .iter()
            .any(|event| ignored.contains(&crate::control::work_key(event)))
            || linear_work_has_ended(work, origin, inputs, policy)
            || !inputs.herdr_snapshot.agents().iter().any(|agent| {
                agent.terminal_id().as_str() == execution.terminal_id
                    && matches!(
                        agent.status(),
                        agent_supervisor_domain::AgentStatus::Blocked
                            | agent_supervisor_domain::AgentStatus::Idle
                            | agent_supervisor_domain::AgentStatus::Done
                    )
                    && !inputs
                        .herdr_snapshot
                        .is_workspace_unresolved(agent.workspace_id())
            })
        {
            continue;
        }
        if state.decisions().iter().any(|decision| {
            (matches!(
                decision.kind().as_str(),
                AGENT_QUESTION | "declared_blocked"
            ) || decision.kind().as_str() == crate::run::KIND_FINISHED_WITHOUT_PR
                && decision.transitions().iter().any(|transition| {
                    transition.to() == agent_supervisor_store::store::DecisionStatus::Sent
                }))
                && decision.event_ids() == origin.event_ids()
                && decision
                    .human_context()
                    .is_some_and(|existing| existing.question == context.question)
        }) {
            continue;
        }
        let Some(question) = context.question.as_ref() else {
            continue;
        };
        let digest = sha256(format!("{}\0{}", origin.id(), question.as_str()).as_bytes());
        let mut id = String::from("agent-question-");
        for byte in digest.iter().take(16) {
            let _ = write!(id, "{byte:02x}");
        }
        let id = DecisionId::parse(id).map_err(RunError::Store)?;
        if state.find_decision(&id).is_none() {
            let mut decision = DecisionRecord::new_pending(
                id,
                DecisionKind::parse(AGENT_QUESTION).map_err(RunError::Store)?,
                origin.event_ids().to_vec(),
                NonEmptyText::parse("Agent requested an operator decision")
                    .map_err(RunError::Validation)?,
                inputs.now.clone(),
            )
            .map_err(RunError::Store)?;
            if let Some(origin_context) = origin.origin_context() {
                decision
                    .set_origin_context(origin_context.clone())
                    .map_err(RunError::Store)?;
            }
            pending.push((decision, context.clone()));
        }
    }
    let mut ids = Vec::new();
    for (decision, context) in pending {
        let id = decision.id().clone();
        state
            .insert_pending_decision(decision)
            .map_err(RunError::Store)?;
        state
            .set_decision_human_context(&id, context)
            .map_err(RunError::Store)?;
        ids.push(id);
    }
    Ok(ids)
}

pub(super) fn linear_work_has_ended(
    work: &str,
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> bool {
    if !decision.event_ids().iter().any(|event| {
        matches!(
            event,
            EventId::Ticket {
                tracker: Tracker::Linear,
                ..
            } | EventId::TicketComment {
                tracker: Tracker::Linear,
                ..
            }
        )
    }) && policy.linear_target(work).is_none()
    {
        return false;
    }
    let Some(linear) = inputs
        .adapter_results
        .iter()
        .find(|result| result.adapter() == AdapterId::Linear)
    else {
        return false;
    };
    if let Some(ticket) = linear
        .tickets()
        .iter()
        .find(|ticket| ticket.key().as_str() == work)
    {
        return matches!(
            ticket.state().as_str(),
            "done" | "completed" | "closed" | "canceled" | "cancelled"
        );
    }
    linear.partial_errors().iter().all(|error| {
        !matches!(
            error.scope(),
            PartialErrorScope::Adapter | PartialErrorScope::Ticket { .. }
        )
    })
}

pub(super) fn linked_work<'a>(
    decision: &'a DecisionRecord,
    inputs: &'a PassInputs,
) -> Option<&'a str> {
    decision
        .human_context()
        .map(|context| context.work_id.as_str())
        .or_else(|| {
            decision.event_ids().iter().find_map(|event| {
                let EventId::Herdr { terminal_id, .. } = event else {
                    return None;
                };
                inputs
                    .herdr_snapshot
                    .agents()
                    .iter()
                    .find(|agent| agent.terminal_id() == terminal_id)
                    .and_then(|agent| agent.issue_key())
                    .map(agent_supervisor_domain::TicketKey::as_str)
            })
        })
}
