use agent_supervisor_domain::EventId;
use agent_supervisor_store::store::{DecisionId, DecisionRecord, DecisionStatus, MachineState};

use crate::{
    plan::PlanPolicy,
    run::{
        KIND_CI_INTERVENTION, KIND_DECLARED_BLOCKED, KIND_FINISHED_WITHOUT_PR, PassInputs,
        ReevaluationOutcome, RunError,
    },
};

use super::{REVIEW_REQUESTED, context_for, questions, reviews::review_obsolete_reason, text};

pub(in crate::run) fn is_inactive_pr_decision(decision: &DecisionRecord) -> bool {
    matches!(
        decision.kind().as_str(),
        KIND_DECLARED_BLOCKED | "workflow_human"
    ) && decision
        .event_ids()
        .iter()
        .any(|event| matches!(event, EventId::PullRequestHead { .. }))
        && decision.event_ids().iter().all(|event| {
            matches!(
                event,
                EventId::PullRequestHead { .. }
                    | EventId::Herdr {
                        status: agent_supervisor_domain::AgentStatus::Working
                            | agent_supervisor_domain::AgentStatus::Idle
                            | agent_supervisor_domain::AgentStatus::Done
                            | agent_supervisor_domain::AgentStatus::Unknown,
                        ..
                    }
            )
        })
}

pub(in crate::run) fn terminal_linear_stall(
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> bool {
    matches!(
        decision.kind().as_str(),
        KIND_DECLARED_BLOCKED | questions::AGENT_QUESTION
    ) && questions::linked_work(decision, inputs)
        .is_some_and(|work| questions::linear_work_has_ended(work, decision, inputs, policy))
}

pub(in crate::run) fn reconcile(
    state: &mut MachineState,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    let mut obsolete = Vec::new();
    let mut contexts = Vec::new();
    for decision in state.decisions() {
        let reason = decision_obsolete_reason(state, decision, inputs, policy);
        if let Some(reason) = reason {
            obsolete.push((decision.id().clone(), text(reason)?));
        } else if decision.is_operator_notification() {
            let context = context_for(state, inputs, decision)?;
            if decision.human_context() != Some(&context) {
                contexts.push((decision.id().clone(), context));
            }
        }
    }
    for (id, context) in contexts {
        state
            .set_decision_human_context(&id, context)
            .map_err(RunError::Store)?;
    }
    let mut ids = questions::auto_resolve_dependency_wait_questions(state, &inputs.now)?;
    for (id, reason) in obsolete {
        if state.active_decision(&id).is_some() {
            state
                .mark_decision_obsolete(&id, inputs.now.clone(), reason)
                .map_err(RunError::Store)?;
            ids.push(id);
        }
    }
    Ok(ids)
}

fn decision_obsolete_reason(
    state: &MachineState,
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Option<String> {
    if is_inactive_pr_decision(decision) {
        return Some("Pull request inactivity does not require a human decision".to_owned());
    }
    if decision.status() != DecisionStatus::AwaitingHuman
        && terminal_linear_stall(decision, inputs, policy)
    {
        return Some("The Linear ticket is no longer active".to_owned());
    }
    if decision.kind().as_str() == REVIEW_REQUESTED {
        return review_obsolete_reason(state, decision, inputs, policy);
    }
    if !matches!(
        decision.kind().as_str(),
        KIND_FINISHED_WITHOUT_PR | KIND_CI_INTERVENTION
    ) {
        return None;
    }
    if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR
        && decision.human_context().is_some_and(|context| {
            crate::run::pr_links::work_is_published(state, context.work_id.as_str(), policy)
        })
    {
        return Some("An open or merged pull request covers the work".to_owned());
    }
    inputs.degraded.iter().find_map(|(adapter, degraded)| {
        match crate::run::evaluate_pending_decision_with_herdr(
            decision,
            *adapter,
            degraded,
            state,
            &inputs.herdr_snapshot,
        ) {
            ReevaluationOutcome::Obsolete { reason } => Some(reason),
            ReevaluationOutcome::Justified | ReevaluationOutcome::DeferredDegraded => None,
        }
    })
}
