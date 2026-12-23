use std::collections::BTreeMap;

use agent_supervisor_domain::EventId;
use agent_supervisor_planning::wakeup::{WakeupGate, WakeupPolicy};
use agent_supervisor_process::route::Agent;
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, MachineState, RunLock, RunMode,
};
use agent_supervisor_webhook::WebhookDelivery;

use crate::run::{
    RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome, evaluate_state_wakeup_gate,
};

#[derive(Default)]
pub(in crate::run) struct NotificationDispatch {
    pub sent_decisions: Vec<DecisionId>,
    pub webhook_deliveries: Vec<WebhookDelivery>,
    pub wakeups: usize,
}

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
    inputs: &crate::run::PassInputs,
    dispatcher: &dyn WakeupDispatcher,
    policy: &WakeupPolicy,
    eligible: &[DecisionRecord],
) -> Result<NotificationDispatch, RunError> {
    let herdr = &inputs.herdr_snapshot;
    let route = &inputs.route_decision;
    let now = &inputs.now;
    if !matches!(
        evaluate_state_wakeup_gate(state, now, policy)?,
        WakeupGate::Allow { .. }
    ) {
        return Ok(NotificationDispatch::default());
    }
    if state.mode() == RunMode::DryRun && route.agent == Agent::None {
        return Ok(NotificationDispatch::default());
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
        return Ok(NotificationDispatch::default());
    }

    let mut grouped = BTreeMap::new();
    for decision in decisions {
        let target = dispatcher.resolve_webhook_target(&decision, state, herdr)?;
        grouped
            .entry(target)
            .or_insert_with(Vec::new)
            .push(decision);
    }

    let mut summary = NotificationDispatch::default();
    for (target, group_decisions) in grouped {
        let batch = WakeupBatch {
            evaluated_at: now.clone(),
            route: route.clone(),
            decisions: group_decisions,
        };
        let (sent, receipt) = if state.mode() == RunMode::DryRun {
            (true, None)
        } else {
            let (outcome, receipt) = dispatcher.dispatch_to_target(&target, &batch)?;
            (outcome == WakeupOutcome::Sent, receipt)
        };
        if sent {
            for decision in &batch.decisions {
                state
                    .mark_decision_sent(decision.id(), now.clone())
                    .map_err(RunError::Store)?;
                summary.sent_decisions.push(decision.id().clone());
            }
            lock.save_state(state).map_err(RunError::Store)?;
            summary.wakeups += 1;
            if let Some(receipt) = receipt {
                summary.webhook_deliveries.push(receipt);
            }
        }
    }
    Ok(summary)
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
