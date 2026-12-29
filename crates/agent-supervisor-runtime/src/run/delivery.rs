use super::{
    BlockedWebhookDelivery, DispatchResult, DispatchSources, PassInputs, RunError, RunPassOptions,
    WakeupBatch, WakeupDispatcher, WakeupOutcome, extract_wakeup_timestamps,
};
use crate::plan::Plan;
use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::Candidate;
use agent_supervisor_store::store::{
    DecisionRecord, DeliveryChannel, MachineState, RunLock, RunMode,
};

mod direct;
#[cfg(test)]
mod tests;
mod verify;
mod webhooks;

pub(super) use verify::{
    VerifiedDispatch, delivery_gate, verify_dispatch, webhook_budget_deferral,
};
use webhooks::dispatch_routed_webhooks;
pub(in crate::run) use webhooks::{
    classify_and_stamp_pending, group_webhook_targets, record_webhook_routes,
    stamp_decision_contexts,
};

#[expect(
    clippy::too_many_arguments,
    reason = "delegates pass delivery and records non-launching human steps from the effective plan"
)]
pub(in crate::run) fn dispatch_and_record_human_steps(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    prepared_plan: &Plan,
    justified_pending: &[DecisionRecord],
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<DispatchResult, RunError> {
    let delivery: Result<DispatchResult, RunError> = (|| {
        let dispatch = dispatch_deliveries(
            lock,
            state,
            inputs,
            justified_pending,
            sources,
            dispatcher,
            options,
        )?;
        if inputs.mode == RunMode::Live
            && !crate::control::is_paused(lock.paths()).map_err(RunError::Store)?
        {
            dispatcher.record_human_steps(
                lock,
                state,
                dispatch.plan.as_ref().unwrap_or(prepared_plan),
                justified_pending,
                options.planning,
                &inputs.now,
            )?;
        }
        let observed = dispatch.herdr.as_ref().unwrap_or(&inputs.herdr_snapshot);
        if stamp_decision_contexts(state, observed, &inputs.active_worktrees, dispatcher)? {
            lock.save_state(state).map_err(RunError::Store)?;
        }
        Ok(dispatch)
    })();
    let obsoleted = super::pass::cleanup_finished_workspaces(
        lock,
        state,
        inputs,
        sources,
        options,
        delivery.as_ref().ok(),
    )?;
    let mut dispatch = delivery?;
    dispatch.obsoleted_decisions.extend(obsoleted);
    Ok(dispatch)
}

pub(super) fn dispatch_deliveries(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    justified_pending: &[DecisionRecord],
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<DispatchResult, RunError> {
    let budget_deferral = if justified_pending.is_empty() {
        None
    } else {
        webhook_budget_deferral(state, &inputs.now, sources.codexbar, options.budget_policy)?
    };
    let mut notifications = if budget_deferral.is_none() {
        super::dispatch::notify(
            lock,
            state,
            inputs,
            sources.herdr,
            dispatcher,
            options.policy,
            options.planning,
            justified_pending,
        )?
    } else {
        super::dispatch::NotificationDispatch::default()
    };
    let skip_planned = [
        inputs.mode == RunMode::Live && !dispatcher.accepts_planned_dispatch(),
        budget_deferral.is_some() && dispatcher.uses_webhook_for_planned_dispatch(),
    ]
    .into_iter()
    .any(std::convert::identity);
    let mut result = if skip_planned {
        DispatchResult::default()
    } else {
        dispatch_wakeups_if_allowed(
            lock,
            state,
            inputs,
            justified_pending,
            sources,
            dispatcher,
            options,
        )?
    };
    result.wakeups += notifications.wakeups;
    notifications.sent_decisions.extend(result.sent_decisions);
    result.sent_decisions = notifications.sent_decisions;
    result.obsoleted_decisions = notifications.obsoleted_decisions;
    notifications
        .webhook_deliveries
        .extend(result.webhook_deliveries);
    result.webhook_deliveries = notifications.webhook_deliveries;
    notifications
        .blocked_webhooks
        .extend(result.blocked_webhooks);
    result.blocked_webhooks = notifications.blocked_webhooks;
    notifications.partial_errors.extend(result.partial_errors);
    result.partial_errors = notifications.partial_errors;
    result.budget_deferral = budget_deferral;
    Ok(result)
}

fn dispatch_wakeups_if_allowed(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    justified_pending: &[DecisionRecord],
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<DispatchResult, RunError> {
    if let Some(result) = delivery_gate(state, inputs, justified_pending, lock.paths(), options)? {
        return Ok(result);
    }
    let mut result = DispatchResult::default();
    let VerifiedDispatch {
        plan: planned,
        route,
        adapters: fresh_adapters,
        herdr: fresh_herdr,
    } = verify_dispatch(
        state,
        sources,
        options.planning,
        &inputs.now,
        lock.paths(),
        justified_pending,
        dispatcher.uses_webhook_for_planned_dispatch(),
    )?;
    if crate::control::is_paused(lock.paths()).map_err(RunError::Store)? {
        return Ok(result);
    }
    let (selected_items, selected, decisions) =
        select_dispatch_batch(&planned, justified_pending, dispatcher.batch_limit());
    result.plan = Some(planned);
    result.herdr = Some(fresh_herdr.clone());
    result.adapters = Some(fresh_adapters.clone());
    if decisions.is_empty() {
        return Ok(result);
    }
    state.set_live_adapters(&fresh_adapters);
    super::dispatch::prune_bindings(state, &fresh_herdr, &inputs.now)?;
    match (inputs.mode, dispatcher.uses_webhook_for_planned_dispatch()) {
        (RunMode::Live, true) => {
            dispatch_routed_webhooks(
                lock,
                state,
                &fresh_herdr,
                &WakeupBatch {
                    evaluated_at: inputs.now.clone(),
                    route,
                    decisions,
                },
                options.planning.webhook_retry,
                dispatcher,
                &mut result,
            )?;
        }
        (RunMode::Live, false) => {
            direct::dispatch_direct_batch(
                lock,
                state,
                &inputs.now,
                &route,
                &selected_items,
                &selected,
                &decisions,
                dispatcher,
                options.planning,
                &mut result,
            )?;
        }
        (RunMode::DryRun, uses_webhook) => {
            let channel = if uses_webhook {
                DeliveryChannel::Webhook
            } else {
                DeliveryChannel::Direct
            };
            finalize_delivery(
                lock,
                state,
                &decisions,
                &selected_items,
                &inputs.now,
                channel,
                WakeupOutcome::Sent,
                &mut result,
            )?;
        }
    }
    Ok(result)
}

fn select_dispatch_batch(
    planned: &Plan,
    justified_pending: &[DecisionRecord],
    limit: usize,
) -> (
    Vec<crate::plan::PlannedItem>,
    Vec<Candidate>,
    Vec<DecisionRecord>,
) {
    let selected_items: Vec<_> = planned
        .items
        .iter()
        .filter(|item| {
            item.reason == agent_supervisor_planning::Reason::Selected
                && justified_pending
                    .iter()
                    .any(|decision| decision.id().as_str() == item.candidate.id)
        })
        .take(limit)
        .cloned()
        .collect();
    let selected: Vec<_> = selected_items
        .iter()
        .map(|item| item.candidate.clone())
        .collect();
    let decisions: Vec<_> = selected
        .iter()
        .filter_map(|candidate| {
            justified_pending
                .iter()
                .find(|decision| decision.id().as_str() == candidate.id)
                .cloned()
        })
        .collect();
    (selected_items, selected, decisions)
}

fn unsubmitted(state: &MachineState, candidate: &Candidate) -> bool {
    state
        .planning()
        .executions
        .get(&candidate.work_id)
        .is_some_and(|execution| execution.decision_id == candidate.id && !execution.submitted)
}

fn record_sent_items(
    state: &mut MachineState,
    decisions: &[DecisionRecord],
    selected_items: &[crate::plan::PlannedItem],
    now: &Timestamp,
    channel: DeliveryChannel,
    result: &mut DispatchResult,
) -> Result<(), RunError> {
    for item in selected_items {
        if let Some(pool) = item.provider_pool.as_deref() {
            super::provider_circuits::activate_probe_if_due(
                state,
                pool,
                &item.candidate.work_id,
                now,
            )?;
        }
    }
    for decision in decisions {
        state
            .mark_decision_sent_via(decision.id(), now.clone(), channel)
            .map_err(RunError::Store)?;
        state
            .planning_mut()
            .retry_after
            .remove(decision.id().as_str());
        result.sent_decisions.push(decision.id().clone());
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "delivery finalization commits channel, decision transitions, probe state and wakeups"
)]
fn finalize_delivery(
    lock: &RunLock,
    state: &mut MachineState,
    decisions: &[DecisionRecord],
    selected_items: &[crate::plan::PlannedItem],
    now: &Timestamp,
    channel: DeliveryChannel,
    outcome: WakeupOutcome,
    result: &mut DispatchResult,
) -> Result<(), RunError> {
    match outcome {
        WakeupOutcome::Sent => {
            record_sent_items(state, decisions, selected_items, now, channel, result)?;
            result.wakeups += 1;
            state.planning_mut().wakeups = extract_wakeup_timestamps(state)?;
        }
        WakeupOutcome::Skipped => {
            result.skipped = true;
        }
    }
    lock.save_state(state).map_err(RunError::Store)
}
