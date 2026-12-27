use std::collections::BTreeMap;

use agent_supervisor_domain::{AgentStatus, EventId, NonEmptyText};
use agent_supervisor_planning::wakeup::{WakeupGate, WakeupPolicy};
use agent_supervisor_process::route::Agent;
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState, RunLock, RunMode,
};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    plan::PlanPolicy,
    run::{
        BlockedWebhookDelivery, CiInterventionAction, FinishedWithoutPrAction, HerdrSource,
        KIND_CI_INTERVENTION, KIND_FINISHED_WITHOUT_PR, ReevaluationOutcome, RunError, WakeupBatch,
        WakeupDispatcher, WakeupOutcome,
        delivery::{
            block_unresolved_webhook_decision, record_webhook_routes, stamp_decision_contexts,
        },
        evaluate::evaluate_ci_failure_events,
        evaluate_state_wakeup_gate,
    },
};

#[derive(Default)]
pub(in crate::run) struct NotificationDispatch {
    pub sent_decisions: Vec<DecisionId>,
    pub obsoleted_decisions: Vec<DecisionId>,
    pub webhook_deliveries: Vec<WebhookDelivery>,
    pub blocked_webhooks: Vec<BlockedWebhookDelivery>,
    pub wakeups: usize,
    pub state_changed: bool,
}

pub(in crate::run) fn is_notification(decision: &DecisionRecord) -> bool {
    decision.is_operator_notification()
}

#[expect(
    clippy::too_many_arguments,
    reason = "notification dispatch joins state, live Herdr recheck source, wakeup policy and dispatcher"
)]
pub(in crate::run) fn notify(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &crate::run::PassInputs,
    herdr_source: &dyn HerdrSource,
    dispatcher: &dyn WakeupDispatcher,
    policy: &WakeupPolicy,
    plan_policy: &PlanPolicy,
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
    let mut candidates: Vec<_> = eligible
        .iter()
        .filter(|decision| {
            decision.status() == DecisionStatus::Pending
                && is_notification(decision)
                && !crate::run::human::is_inactive_pr_decision(decision)
        })
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Ok(NotificationDispatch::default());
    }

    candidates
        .sort_by_key(|decision| decision.kind().as_str() != crate::run::human::REVIEW_REQUESTED);
    let mut summary = NotificationDispatch::default();
    let decisions = filter_deliverable(
        state,
        inputs,
        herdr_source,
        dispatcher,
        plan_policy,
        eligible,
        candidates,
        &mut summary,
    )?;
    if summary.state_changed || !summary.obsoleted_decisions.is_empty() {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    if decisions.is_empty() {
        return Ok(summary);
    }

    let grouped =
        group_notification_targets(lock, state, herdr, now, dispatcher, decisions, &mut summary)?;
    deliver_notification_groups(lock, state, now, route, dispatcher, grouped, &mut summary)?;
    Ok(summary)
}

fn group_notification_targets(
    lock: &RunLock,
    state: &mut MachineState,
    herdr: &agent_supervisor_process::herdr::HerdrSnapshot,
    now: &agent_supervisor_domain::Timestamp,
    dispatcher: &dyn WakeupDispatcher,
    decisions: Vec<DecisionRecord>,
    summary: &mut NotificationDispatch,
) -> Result<BTreeMap<crate::webhook::WebhookRouteTarget, Vec<DecisionRecord>>, RunError> {
    stamp_decision_contexts(state, herdr, &[], dispatcher)?;
    let mut grouped = BTreeMap::new();
    let mut blocked_any = false;
    for decision in decisions {
        let current = state
            .active_decision(decision.id())
            .cloned()
            .unwrap_or(decision);
        match dispatcher.resolve_webhook_target(&current, state, herdr) {
            Ok(target) => {
                grouped.entry(target).or_insert_with(Vec::new).push(current);
            }
            Err(RunError::WebhookOriginUnresolved {
                decision_id,
                message,
            }) => {
                block_unresolved_webhook_decision(
                    state,
                    &decision_id,
                    now,
                    &message,
                    &mut summary.blocked_webhooks,
                )?;
                blocked_any = true;
            }
            Err(error) => return Err(error),
        }
    }
    if blocked_any {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(grouped)
}

fn deliver_notification_groups(
    lock: &RunLock,
    state: &mut MachineState,
    now: &agent_supervisor_domain::Timestamp,
    route: &agent_supervisor_process::route::RouteDecision,
    dispatcher: &dyn WakeupDispatcher,
    grouped: BTreeMap<crate::webhook::WebhookRouteTarget, Vec<DecisionRecord>>,
    summary: &mut NotificationDispatch,
) -> Result<(), RunError> {
    for (target, group_decisions) in grouped {
        let (sent, receipt, batch_decisions) = if state.mode() == RunMode::DryRun {
            (true, None, group_decisions)
        } else {
            let before_route = state.clone();
            let routed_decisions =
                record_webhook_routes(state, &group_decisions, &target, dispatcher)?;
            lock.save_state(state).map_err(RunError::Store)?;
            let batch = WakeupBatch {
                evaluated_at: now.clone(),
                route: route.clone(),
                decisions: routed_decisions.clone(),
            };
            let (outcome, receipt) = dispatcher.dispatch_to_target(&target, &batch)?;
            if outcome == WakeupOutcome::Skipped {
                *state = before_route;
                lock.save_state(state).map_err(RunError::Store)?;
            }
            (outcome == WakeupOutcome::Sent, receipt, routed_decisions)
        };
        if sent {
            for decision in &batch_decisions {
                state
                    .mark_decision_sent_via(decision.id(), now.clone(), DeliveryChannel::Webhook)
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
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "pre-delivery recheck filters pending notifications against live Herdr and CI state"
)]
fn filter_deliverable(
    state: &mut MachineState,
    inputs: &crate::run::PassInputs,
    herdr_source: &dyn HerdrSource,
    dispatcher: &dyn WakeupDispatcher,
    plan_policy: &PlanPolicy,
    eligible: &[DecisionRecord],
    candidates: Vec<DecisionRecord>,
    summary: &mut NotificationDispatch,
) -> Result<Vec<DecisionRecord>, RunError> {
    let mut decisions = Vec::with_capacity(candidates.len());
    for decision in candidates {
        if targets_unresolved_workspace(&decision, &inputs.herdr_snapshot) {
            continue;
        }
        if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR {
            if super::bound_finished_without_pr_status(state, &inputs.herdr_snapshot, &decision)
                == Some(AgentStatus::Unknown)
            {
                continue;
            }
            let action = if state.mode() == RunMode::Live {
                dispatcher.recheck_finished_without_pr(&decision, state, herdr_source)?
            } else {
                super::recheck_finished_without_pr_snapshot(
                    &decision,
                    state,
                    &inputs.herdr_snapshot,
                )
            };
            match action {
                FinishedWithoutPrAction::Deliver => {}
                FinishedWithoutPrAction::Suppress {
                    work_id,
                    reset_confirmation,
                } => {
                    if reset_confirmation && let Some(work) = work_id {
                        if let Some(exec) = state.planning_mut().executions.get_mut(&work) {
                            exec.clear_completion_observation();
                        }
                        super::finish_alerts::resolve_missing_pr_incident(
                            state,
                            &work,
                            &inputs.now,
                        );
                        summary.state_changed = true;
                    }
                    continue;
                }
                FinishedWithoutPrAction::Obsolete { reason, work_id } => {
                    state
                        .mark_decision_obsolete(
                            decision.id(),
                            inputs.now.clone(),
                            NonEmptyText::parse(reason).map_err(RunError::Validation)?,
                        )
                        .map_err(RunError::Store)?;
                    if let Some(work) = work_id {
                        if let Some(exec) = state.planning_mut().executions.get_mut(&work) {
                            exec.clear_completion_observation();
                        }
                        super::finish_alerts::resolve_missing_pr_incident(
                            state,
                            &work,
                            &inputs.now,
                        );
                    }
                    summary.obsoleted_decisions.push(decision.id().clone());
                    summary.state_changed = true;
                    continue;
                }
            }
        }
        if decision.kind().as_str() == KIND_CI_INTERVENTION {
            let action = if let ReevaluationOutcome::Obsolete { reason } =
                evaluate_ci_failure_events(decision.event_ids(), state.adapters())
            {
                CiInterventionAction::Obsolete { reason }
            } else if state.mode() == RunMode::Live {
                dispatcher.evaluate_ci_intervention(
                    &decision,
                    state,
                    &inputs.herdr_snapshot,
                    plan_policy,
                    eligible,
                )?
            } else {
                CiInterventionAction::Deliver
            };
            match action {
                CiInterventionAction::Deliver => {}
                CiInterventionAction::SuppressLocallyHandled => continue,
                CiInterventionAction::Obsolete { reason } => {
                    state
                        .mark_decision_obsolete(
                            decision.id(),
                            inputs.now.clone(),
                            NonEmptyText::parse(reason).map_err(RunError::Validation)?,
                        )
                        .map_err(RunError::Store)?;
                    summary.obsoleted_decisions.push(decision.id().clone());
                    continue;
                }
            }
        }
        decisions.push(decision);
    }
    Ok(decisions)
}

fn targets_unresolved_workspace(
    decision: &DecisionRecord,
    herdr: &agent_supervisor_process::herdr::HerdrSnapshot,
) -> bool {
    decision.kind().as_str() == "declared_blocked"
        && decision.event_ids().iter().any(|event| {
            matches!(
                event,
                EventId::Herdr { terminal_id, .. }
                    if herdr.agents().iter().any(|agent| {
                        agent.terminal_id() == terminal_id
                            && herdr.is_workspace_unresolved(agent.workspace_id())
                    })
            )
        })
}
