use agent_supervisor_domain::{EventId, Timestamp};
use agent_supervisor_planning::wakeup::{WakeupGate, WakeupPolicy};
use agent_supervisor_process::route::{Agent, RouteDecision};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, MachineState, RunLock, RunMode,
};

use crate::run::{
    RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome, evaluate_state_wakeup_gate,
};

pub(in crate::run) fn is_notification(decision: &DecisionRecord) -> bool {
    (decision.kind().as_str() == "declared_blocked"
        && decision
            .event_ids()
            .iter()
            .any(|event| matches!(event, EventId::Herdr { .. })))
        || matches!(
            decision.kind().as_str(),
            "ci_intervention"
                | "workflow_human"
                | "finished_without_pr"
                | "dispatch_start_unverified"
        )
}

pub(in crate::run) fn notify(
    lock: &RunLock,
    state: &mut MachineState,
    dispatcher: &dyn WakeupDispatcher,
    route: &RouteDecision,
    now: &Timestamp,
    policy: &WakeupPolicy,
    eligible: &[DecisionRecord],
) -> Result<Vec<DecisionId>, RunError> {
    if !matches!(
        evaluate_state_wakeup_gate(state, now, policy)?,
        WakeupGate::Allow { .. }
    ) {
        return Ok(Vec::new());
    }
    if state.mode() == RunMode::DryRun && route.agent == Agent::None {
        return Ok(Vec::new());
    }
    let decisions: Vec<_> = eligible
        .iter()
        .filter(|decision| {
            decision.status() == DecisionStatus::Pending
                && (is_notification(decision) || lone_stall(decision, eligible))
        })
        .cloned()
        .collect();
    if decisions.is_empty() {
        return Ok(Vec::new());
    }
    let batch = WakeupBatch {
        evaluated_at: now.clone(),
        route: route.clone(),
        decisions,
    };
    if state.mode() == RunMode::DryRun || dispatcher.dispatch(&batch)? == WakeupOutcome::Sent {
        for decision in &batch.decisions {
            state
                .mark_decision_sent(decision.id(), now.clone())
                .map_err(RunError::Store)?;
        }
        lock.save_state(state).map_err(RunError::Store)?;
        return Ok(batch
            .decisions
            .iter()
            .map(|decision| decision.id().clone())
            .collect());
    }
    Ok(Vec::new())
}

fn lone_stall(decision: &DecisionRecord, eligible: &[DecisionRecord]) -> bool {
    decision.kind().as_str() == "declared_blocked"
        && !eligible.iter().any(|other| {
            other.id() != decision.id()
                && !is_notification(other)
                && other.kind().as_str() != "declared_blocked"
                && other.event_ids().iter().any(|event| {
                    decision
                        .event_ids()
                        .iter()
                        .any(|own| crate::control::work_key(event) == crate::control::work_key(own))
                })
        })
}
