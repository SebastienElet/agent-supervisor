use std::collections::BTreeMap;

use agent_supervisor_domain::PartialError;
use agent_supervisor_planning::wakeup::{WakeupGate, WakeupPolicy};
use agent_supervisor_process::route::Agent;
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState, RunLock, RunMode,
};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    plan::PlanPolicy,
    run::{
        BlockedWebhookDelivery, CiInterventionAction, HerdrSource, RunError, WakeupBatch,
        WakeupDispatcher, WakeupOutcome,
        delivery::{
            block_unresolved_webhook_decision, record_webhook_routes, stamp_decision_contexts,
        },
        evaluate_state_wakeup_gate,
    },
};

#[derive(Default)]
pub(in crate::run) struct NotificationDispatch {
    pub sent_decisions: Vec<DecisionId>,
    pub obsoleted_decisions: Vec<DecisionId>,
    pub webhook_deliveries: Vec<WebhookDelivery>,
    pub blocked_webhooks: Vec<BlockedWebhookDelivery>,
    pub partial_errors: Vec<PartialError>,
    pub wakeups: usize,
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
    let mut summary = NotificationDispatch::default();
    recheck_ci_interventions(
        lock,
        state,
        herdr,
        now,
        dispatcher,
        plan_policy,
        eligible,
        &mut summary,
    )?;
    if !matches!(
        evaluate_state_wakeup_gate(state, now, policy)?,
        WakeupGate::Allow { .. }
    ) {
        return Ok(summary);
    }
    if state.mode() == RunMode::DryRun && route.agent == Agent::None {
        return Ok(summary);
    }
    let mut decisions: Vec<_> = eligible
        .iter()
        .filter(|decision| {
            decision.status() == DecisionStatus::Pending
                && matches!(
                    decision.kind().as_str(),
                    "agent_question" | "declared_blocked"
                )
                && !crate::run::human::is_inactive_pr_decision(decision)
                && question_is_current(state, inputs, decision, plan_policy)
        })
        .cloned()
        .collect();
    if decisions.is_empty() {
        return Ok(summary);
    }
    if state.mode() == RunMode::Live {
        let fresh = herdr_source.read_snapshot().map_err(RunError::Herdr)?;
        let mut verified = Vec::new();
        for decision in decisions {
            let Some(agent) = crate::run::human::linked_agent(state, &fresh, &decision) else {
                continue;
            };
            let same_stop =
                crate::run::human::linked_agent(state, herdr, &decision).is_some_and(|previous| {
                    previous.terminal_id() == agent.terminal_id()
                        && previous.state_change_seq() == agent.state_change_seq()
                        && previous.completion_seq() == agent.completion_seq()
                });
            if same_stop && !dispatcher.recheck_work_publication(state, agent.terminal_id())? {
                verified.push(decision);
            }
        }
        decisions = verified;
    }
    decisions.sort_by_key(|decision| decision.kind().as_str() != "agent_question");
    let mut announced = std::collections::BTreeSet::new();
    decisions.retain(|decision| {
        let Some(context) = decision.human_context() else {
            return false;
        };
        announced.insert((
            decision.origin_context().cloned(),
            context.work_id.clone(),
            context.question.clone(),
        ))
    });

    let grouped =
        group_notification_targets(lock, state, herdr, now, dispatcher, decisions, &mut summary)?;
    deliver_notification_groups(lock, state, now, route, dispatcher, grouped, &mut summary)?;
    Ok(summary)
}

#[expect(
    clippy::too_many_arguments,
    reason = "CI intervention recheck updates state, diagnostics and summary under the run lock"
)]
fn recheck_ci_interventions(
    lock: &RunLock,
    state: &mut MachineState,
    herdr: &agent_supervisor_process::herdr::HerdrSnapshot,
    now: &agent_supervisor_domain::Timestamp,
    dispatcher: &dyn WakeupDispatcher,
    plan_policy: &PlanPolicy,
    eligible: &[DecisionRecord],
    summary: &mut NotificationDispatch,
) -> Result<(), RunError> {
    let mut state_dirty = false;
    for decision in eligible {
        if decision.kind().as_str() != crate::run::KIND_CI_INTERVENTION
            || state.mode() != RunMode::Live
        {
            continue;
        }
        match dispatcher.evaluate_ci_intervention(decision, state, herdr, plan_policy, eligible)? {
            CiInterventionAction::Obsolete { reason } => {
                state
                    .mark_decision_obsolete(
                        decision.id(),
                        now.clone(),
                        agent_supervisor_domain::NonEmptyText::parse(reason)
                            .map_err(RunError::Validation)?,
                    )
                    .map_err(RunError::Store)?;
                summary.obsoleted_decisions.push(decision.id().clone());
                state_dirty = true;
            }
            CiInterventionAction::DeliverLogUnavailable {
                fingerprint,
                diagnostic,
            } => {
                let inserted = state
                    .planning_mut()
                    .ci_log_diagnostics
                    .insert(fingerprint, diagnostic.clone())
                    .as_deref()
                    != Some(diagnostic.as_str());
                if inserted {
                    state_dirty = true;
                    if let Some(partial) =
                        super::ci_logs::log_unavailable_partial_error(state, decision, &diagnostic)?
                        && !summary.partial_errors.contains(&partial)
                    {
                        summary.partial_errors.push(partial);
                    }
                }
            }
            CiInterventionAction::Deliver | CiInterventionAction::SuppressLocallyHandled => {}
        }
    }
    if state_dirty {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(())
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
        let before_delivery = state.clone();
        let routed = if state.mode() == RunMode::Live {
            record_webhook_routes(state, &group_decisions, &target, dispatcher)?
        } else {
            group_decisions
        };
        for decision in &routed {
            state
                .mark_decision_sent_via(decision.id(), now.clone(), DeliveryChannel::Webhook)
                .map_err(RunError::Store)?;
        }
        lock.save_state(state).map_err(RunError::Store)?;
        let receipt = if state.mode() == RunMode::Live {
            let batch = WakeupBatch {
                evaluated_at: now.clone(),
                route: route.clone(),
                decisions: routed.clone(),
            };
            match dispatcher.dispatch_to_target(&target, &batch) {
                Ok((WakeupOutcome::Sent, receipt)) => receipt,
                Ok((WakeupOutcome::Skipped, _)) => {
                    *state = before_delivery;
                    lock.save_state(state).map_err(RunError::Store)?;
                    continue;
                }
                Err(error @ RunError::WebhookRejected { .. }) => {
                    *state = before_delivery;
                    lock.save_state(state).map_err(RunError::Store)?;
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        summary
            .sent_decisions
            .extend(routed.iter().map(|decision| decision.id().clone()));
        summary.wakeups += 1;
        if let Some(receipt) = receipt {
            summary.webhook_deliveries.push(receipt);
        }
    }
    Ok(())
}

fn question_is_current(
    state: &MachineState,
    inputs: &crate::run::PassInputs,
    decision: &DecisionRecord,
    policy: &PlanPolicy,
) -> bool {
    let Some(context) = decision.human_context() else {
        return false;
    };
    let work = context.work_id.as_str();
    let Some(question) = context.question.as_ref() else {
        return false;
    };
    if crate::run::human::should_auto_resolve_wait_question(state, work, question.as_str()) {
        return false;
    }
    !decision
        .transitions()
        .iter()
        .any(|transition| transition.to() == DecisionStatus::Sent)
        && crate::run::human::linked_agent(state, &inputs.herdr_snapshot, decision).is_some()
        && !state.planning().ignored_work.contains(work)
        && !crate::run::pr_links::work_is_published(state, work, policy)
        && !state
            .decisions()
            .iter()
            .chain(state.history())
            .any(|previous| {
                previous.id() != decision.id()
                    && matches!(
                        previous.kind().as_str(),
                        "agent_question" | "declared_blocked" | "finished_without_pr"
                    )
                    && previous.human_context() == Some(context)
                    && previous.origin_context() == decision.origin_context()
                    && previous
                        .transitions()
                        .iter()
                        .any(|transition| transition.to() == DecisionStatus::Sent)
            })
}
