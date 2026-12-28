use std::collections::BTreeMap;

use agent_supervisor_domain::{NonEmptyText, Timestamp, add_duration};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DeliveryChannel, MachineState, PersistedWebhookRoute, RunLock,
};

use super::{
    BlockedWebhookDelivery, DispatchResult, RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome,
    finalize_delivery,
};
use crate::webhook::{DecisionRetryPolicy, WebhookRouteTarget};

pub(in crate::run) fn classify_and_stamp_pending(
    state: &mut MachineState,
    _lock: &RunLock,
    inputs: &crate::run::PassInputs,
    dispatcher: &dyn WakeupDispatcher,
    options: crate::run::RunPassOptions<'_>,
) -> Result<(Vec<DecisionRecord>, usize), RunError> {
    let (justified_pending, deferred_count) = crate::run::classify_pending_decisions(
        state,
        &inputs.degraded,
        &inputs.herdr_snapshot,
        options.planning,
    );
    stamp_decision_contexts(
        state,
        &inputs.herdr_snapshot,
        &inputs.active_worktrees,
        dispatcher,
    )?;
    let refreshed = justified_pending
        .into_iter()
        .map(|decision| {
            state
                .active_decision(decision.id())
                .cloned()
                .unwrap_or(decision)
        })
        .collect();
    Ok((refreshed, deferred_count))
}

pub(in crate::run) fn stamp_decision_contexts(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    worktrees: &[ActiveWorktree],
    dispatcher: &dyn WakeupDispatcher,
) -> Result<bool, RunError> {
    let Some(routing) = dispatcher.webhook_routing() else {
        return Ok(false);
    };
    let updates: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| decision.origin_context().is_none())
        .filter_map(|decision| {
            routing
                .resolve_unique_context(decision, state, herdr, worktrees)
                .map(|context| (decision.id().clone(), context))
        })
        .collect();
    let mut changed = false;
    for (id, context) in updates {
        let context = NonEmptyText::parse(context).map_err(RunError::Validation)?;
        state
            .set_decision_origin_context(&id, context)
            .map_err(RunError::Store)?;
        changed = true;
    }
    Ok(changed)
}

fn block_unresolved_webhook_decision(
    state: &mut MachineState,
    decision_id: &DecisionId,
    now: &Timestamp,
    message: &str,
    blocked: &mut Vec<BlockedWebhookDelivery>,
) -> Result<(), RunError> {
    let reason_text = format!("Webhook delivery blocked: {message}");
    let reason = NonEmptyText::parse(reason_text.clone()).map_err(RunError::Validation)?;
    state
        .await_decision_human(decision_id, now.clone(), reason)
        .map_err(RunError::Store)?;
    state
        .planning_mut()
        .retry_after
        .remove(decision_id.as_str());
    blocked.push(BlockedWebhookDelivery {
        decision_id: decision_id.clone(),
        reason: reason_text,
    });
    Ok(())
}

pub(in crate::run) fn record_webhook_routes(
    state: &mut MachineState,
    decisions: &[DecisionRecord],
    target: &WebhookRouteTarget,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<Vec<DecisionRecord>, RunError> {
    let persist_legacy = dispatcher
        .webhook_routing()
        .is_some_and(|routing| !routing.context_destinations.is_empty());
    if *target == WebhookRouteTarget::Legacy && !persist_legacy {
        return Ok(decisions.to_vec());
    }
    let mut updated = Vec::with_capacity(decisions.len());
    for decision in decisions {
        let route = match target {
            WebhookRouteTarget::Legacy => PersistedWebhookRoute::Legacy {
                context: decision.origin_context().cloned(),
            },
            WebhookRouteTarget::Named {
                context,
                destination,
            } => PersistedWebhookRoute::Named {
                context: NonEmptyText::parse(context.as_str()).map_err(RunError::Validation)?,
                destination: NonEmptyText::parse(destination.as_str())
                    .map_err(RunError::Validation)?,
            },
        };
        state
            .record_decision_webhook_route(decision.id(), route)
            .map_err(RunError::Store)?;
        let refreshed = state
            .active_decision(decision.id())
            .cloned()
            .unwrap_or_else(|| decision.clone());
        updated.push(refreshed);
    }
    Ok(updated)
}

pub(in crate::run) fn group_webhook_targets(
    lock: &RunLock,
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    now: &Timestamp,
    dispatcher: &dyn WakeupDispatcher,
    decisions: &[DecisionRecord],
    blocked: &mut Vec<BlockedWebhookDelivery>,
) -> Result<BTreeMap<WebhookRouteTarget, Vec<DecisionRecord>>, RunError> {
    stamp_decision_contexts(state, herdr, &[], dispatcher)?;
    let mut grouped = BTreeMap::new();
    let mut blocked_any = false;
    for decision in decisions {
        let current = state
            .active_decision(decision.id())
            .cloned()
            .unwrap_or_else(|| decision.clone());
        match dispatcher.resolve_webhook_target(&current, state, herdr) {
            Ok(target) => {
                grouped.entry(target).or_insert_with(Vec::new).push(current);
            }
            Err(RunError::WebhookOriginUnresolved {
                decision_id,
                message,
            }) => {
                block_unresolved_webhook_decision(state, &decision_id, now, &message, blocked)?;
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

pub(super) fn dispatch_routed_webhooks(
    lock: &RunLock,
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    template: &WakeupBatch,
    retry_policy: DecisionRetryPolicy,
    dispatcher: &dyn WakeupDispatcher,
    result: &mut DispatchResult,
) -> Result<(), RunError> {
    let now = &template.evaluated_at;
    let route = &template.route;
    let grouped = group_webhook_targets(
        lock,
        state,
        herdr,
        now,
        dispatcher,
        &template.decisions,
        &mut result.blocked_webhooks,
    )?;
    for (target, group_decisions) in grouped {
        let before_route = state.clone();
        let routed_decisions = record_webhook_routes(state, &group_decisions, &target, dispatcher)?;
        let previous = state.clone();
        record_delivery_attempt(lock, state, &routed_decisions, now, retry_policy)?;
        let batch = WakeupBatch {
            evaluated_at: now.clone(),
            route: route.clone(),
            decisions: routed_decisions.clone(),
        };
        let (outcome, receipt) = match dispatcher.dispatch_to_target(&target, &batch) {
            Ok(delivery) => delivery,
            Err(error) => {
                if matches!(
                    error,
                    RunError::WebhookRejected {
                        status_code: 300..=599
                    }
                ) {
                    *state = previous;
                    lock.save_state(state).map_err(RunError::Store)?;
                }
                return Err(error);
            }
        };
        if outcome == WakeupOutcome::Skipped {
            *state = before_route;
        }
        if let Some(receipt) = receipt {
            result.webhook_deliveries.push(receipt);
        }
        finalize_delivery(
            lock,
            state,
            &routed_decisions,
            &[],
            now,
            DeliveryChannel::Webhook,
            outcome,
            result,
        )?;
    }
    Ok(())
}

fn record_delivery_attempt(
    lock: &RunLock,
    state: &mut MachineState,
    decisions: &[DecisionRecord],
    now: &Timestamp,
    policy: DecisionRetryPolicy,
) -> Result<(), RunError> {
    let deadline = add_duration(
        now,
        std::time::Duration::from_secs(u64::from(policy.ack_timeout_secs.get())),
    )
    .map_err(|error| RunError::WakeupDispatch {
        message: error.to_string(),
    })?;
    for decision in decisions {
        state
            .planning_mut()
            .retry_after
            .insert(decision.id().to_string(), deadline.clone());
    }
    lock.save_state(state).map_err(RunError::Store)
}
