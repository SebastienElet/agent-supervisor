use agent_supervisor_domain::{EventId, Timestamp};
use agent_supervisor_store::store::{DecisionId, DecisionRecord, DecisionStatus, MachineState};

use crate::run::{
    KIND_DECLARED_BLOCKED, KIND_FINISHED_WITHOUT_PR, RunError,
    dispatch::{WORKTREE_COLLISION_PREFIX, WORKTREE_DISPATCH_CONFLICT_PREFIX},
};

use super::{REVIEW_REQUESTED, questions, text};

#[derive(Default)]
struct LegacyRetirements {
    resume_collisions: Vec<DecisionId>,
    obsolete: Vec<(DecisionId, &'static str)>,
    clear_questions: Vec<DecisionId>,
}

pub(in crate::run) fn retire_legacy_ticket_decisions(
    state: &mut MachineState,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let plan = collect_legacy_retirements(state);

    let non_review_collisions: Vec<DecisionId> = state
        .planning()
        .worktree_collisions
        .keys()
        .filter(|id| {
            state
                .find_decision(id)
                .is_none_or(|decision| !is_direct_review_decision(state, decision))
        })
        .cloned()
        .collect();
    for id in non_review_collisions {
        state.planning_mut().worktree_collisions.remove(&id);
    }

    if !plan.resume_collisions.is_empty() {
        let reason = text("Retired legacy worktree collision wait on upgrade")?;
        for id in plan.resume_collisions {
            if state.active_decision(&id).is_some() {
                state
                    .resume_resolved_human_wait(&id, now.clone(), reason.clone())
                    .map_err(RunError::Store)?;
            }
        }
    }
    for id in plan.clear_questions {
        let _ = state.take_agent_question(&id);
    }
    let mut retired = Vec::new();
    for (id, reason) in plan.obsolete {
        if state.active_decision(&id).is_some() {
            state
                .mark_decision_obsolete(&id, now.clone(), text(reason)?)
                .map_err(RunError::Store)?;
            retired.push(id);
        }
    }
    Ok(retired)
}

fn collect_legacy_retirements(state: &MachineState) -> LegacyRetirements {
    let mut plan = LegacyRetirements::default();
    for decision in state.decisions() {
        if is_direct_review_decision(state, decision) {
            continue;
        }
        let id = decision.id().clone();
        if decision.kind().as_str() == "cleanup_revision_ambiguous" {
            plan.obsolete
                .push((id, "Retired legacy cleanup ambiguity decision on upgrade"));
            continue;
        }
        if decision.status() == DecisionStatus::AwaitingHuman && is_collision_wait(state, decision)
        {
            plan.resume_collisions.push(id);
            continue;
        }
        if decision.kind().as_str() == questions::AGENT_QUESTION
            && decision.human_context().is_none_or(|ctx| !ctx.explicit)
        {
            plan.obsolete
                .push((id, "Retired legacy inferred question on upgrade"));
            continue;
        }
        if decision.status() == DecisionStatus::AwaitingHuman
            && matches!(
                decision.kind().as_str(),
                KIND_DECLARED_BLOCKED | KIND_FINISHED_WITHOUT_PR
            )
            && is_managed_ticket_decision(state, decision)
            && decision
                .human_context()
                .is_some_and(|ctx| !ctx.explicit && ctx.question.is_some())
        {
            plan.obsolete
                .push((id, "Retired legacy parked human wait on upgrade"));
            continue;
        }
        if is_managed_ticket_decision(state, decision)
            && decision
                .human_context()
                .is_some_and(|ctx| !ctx.explicit && ctx.question.is_some())
        {
            plan.clear_questions.push(id);
        }
    }
    for decision in state.history() {
        if !is_direct_review_decision(state, decision)
            && is_managed_ticket_decision(state, decision)
            && decision
                .human_context()
                .is_some_and(|ctx| !ctx.explicit && ctx.question.is_some())
        {
            plan.clear_questions.push(decision.id().clone());
        }
    }
    plan
}

fn is_collision_wait(state: &MachineState, decision: &DecisionRecord) -> bool {
    state
        .planning()
        .worktree_collisions
        .contains_key(decision.id())
        || decision
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .is_some_and(|reason| {
                reason.as_str().starts_with(WORKTREE_COLLISION_PREFIX)
                    || reason
                        .as_str()
                        .starts_with(WORKTREE_DISPATCH_CONFLICT_PREFIX)
            })
}

fn is_managed_ticket_decision(state: &MachineState, decision: &DecisionRecord) -> bool {
    if decision
        .event_ids()
        .iter()
        .any(|event| matches!(event, EventId::Ticket { .. }))
    {
        return true;
    }
    decision.event_ids().iter().any(|event| {
        matches!(event, EventId::Herdr { terminal_id, .. }
            if state.planning().executions.values().any(|exec| exec.terminal_id == terminal_id.as_str())
                || state.planning().session_cleanups.contains_key(terminal_id.as_str()))
    })
}

fn is_direct_review_decision(state: &MachineState, decision: &DecisionRecord) -> bool {
    if decision.kind().as_str() == REVIEW_REQUESTED {
        return true;
    }
    decision.event_ids().iter().any(|event| {
        matches!(event, EventId::PullRequestHead { .. })
            && (state.planning().direct_reviews.contains_key(event)
                || state
                    .decisions()
                    .iter()
                    .chain(state.history().iter())
                    .any(|other| {
                        other.kind().as_str() == REVIEW_REQUESTED
                            && other.event_ids().contains(event)
                    }))
    })
}
