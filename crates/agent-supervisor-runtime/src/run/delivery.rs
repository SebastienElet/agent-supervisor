use super::{
    BlockedWebhookDelivery, DegradedScopes, DispatchResult, DispatchSources, PassInputs, RunError,
    RunPassOptions, WakeupBatch, WakeupDispatcher, WakeupOutcome, debounce,
    extract_wakeup_timestamps, planning,
};
use crate::{
    budget::evaluate_state_budget_gate,
    plan::{Plan, PlanPolicy},
    route::route_for_policy,
};
use agent_supervisor_collect::polling::POLL_INTERVAL_CODE;
use agent_supervisor_domain::{
    AdapterResult, ErrorCode, PartialError, PartialErrorScope, Timestamp,
};
use agent_supervisor_planning::{
    Candidate, StepTrigger,
    budget::{BudgetDeferral, BudgetGate, BudgetPolicy},
    wakeup::WakeupGate,
};
use agent_supervisor_process::{
    herdr::HerdrSnapshot,
    route::{Agent, CodexbarRunner, RouteDecision},
};
use agent_supervisor_store::store::{
    DecisionRecord, DeliveryChannel, MachineState, RunLock, RunMode, StatePaths,
};
use std::collections::BTreeMap;

mod direct;
#[cfg(test)]
mod tests;
mod webhooks;
use webhooks::dispatch_routed_webhooks;
pub(in crate::run) use webhooks::{
    block_unresolved_webhook_decision, classify_and_stamp_pending, record_webhook_routes,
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
    let mut result = if (inputs.mode == RunMode::Live && !dispatcher.accepts_planned_dispatch())
        || budget_deferral.is_some() && dispatcher.uses_webhook_for_planned_dispatch()
    {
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
        plan: mut planned,
        route,
        adapters: fresh_adapters,
        herdr: fresh_herdr,
    } = verify_dispatch(state, sources, options.planning, &inputs.now, lock.paths())?;
    if crate::control::is_paused(lock.paths()).map_err(RunError::Store)? {
        return Ok(result);
    }
    if inputs.mode == RunMode::Live {
        for item in &mut planned.items {
            if item.reason == agent_supervisor_planning::Reason::Selected
                && (dispatcher.uses_webhook_for_planned_dispatch()
                    && item.candidate.kind == agent_supervisor_planning::CandidateKind::Review
                    || !super::human::can_resume_stopped_agent(
                        state,
                        &fresh_herdr,
                        sources.herdr,
                        &item.candidate,
                    ))
            {
                item.reason = agent_supervisor_planning::Reason::Blocked;
                "BLOCKED".clone_into(&mut item.explanation);
            }
        }
    }
    result.plan = Some(planned.clone());
    result.herdr = Some(fresh_herdr.clone());
    result.adapters = Some(fresh_adapters.clone());
    if dispatcher.uses_webhook_for_planned_dispatch() && inputs.mode == RunMode::Live {
        planned
            .items
            .retain(|item| item.candidate.kind != agent_supervisor_planning::CandidateKind::Review);
    }
    let (selected_items, selected, decisions) =
        select_dispatch_batch(&planned, justified_pending, dispatcher.batch_limit());
    if decisions.is_empty() {
        return Ok(result);
    }
    state.set_live_adapters(&fresh_adapters);
    super::dispatch::prune_bindings(state, &fresh_herdr, &inputs.now)?;
    let webhook = dispatcher.uses_webhook_for_planned_dispatch() && inputs.mode == RunMode::Live;
    if webhook {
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
        return Ok(result);
    }
    if inputs.mode == RunMode::Live {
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
        return Ok(result);
    }
    let channel = if dispatcher.uses_webhook_for_planned_dispatch() {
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

pub(super) fn delivery_gate(
    state: &MachineState,
    inputs: &PassInputs,
    pending: &[DecisionRecord],
    paths: &StatePaths,
    options: RunPassOptions<'_>,
) -> Result<Option<DispatchResult>, RunError> {
    let has_unmeasured_opt_in = options
        .planning
        .provider_pools
        .values()
        .any(|pool| !pool.requires_measured_quota());
    if pending.is_empty()
        || (inputs.route_decision.agent == Agent::None && !has_unmeasured_opt_in)
        || crate::control::is_paused(paths).map_err(RunError::Store)?
    {
        return Ok(Some(DispatchResult::default()));
    }

    let policy = if pending.iter().any(|decision| {
        planning::decision_candidate(decision, state, &inputs.herdr_snapshot)
            .is_some_and(|candidate| candidate.trigger == StepTrigger::IssueStart)
    }) {
        options.policy.without_debounce()
    } else {
        *options.policy
    };
    Ok(
        match debounce::evaluate_state_wakeup_gate(state, &inputs.now, &policy)? {
            WakeupGate::Allow { .. } => None,
            WakeupGate::Defer(deferral) => Some(DispatchResult {
                wakeup_deferral: Some(deferral),
                ..DispatchResult::default()
            }),
        },
    )
}

pub(super) fn webhook_budget_deferral(
    state: &MachineState,
    now: &Timestamp,
    codexbar: &dyn CodexbarRunner,
    policy: Option<&BudgetPolicy>,
) -> Result<Option<BudgetDeferral>, RunError> {
    let Some(policy) = policy else {
        return Ok(None);
    };
    match evaluate_state_budget_gate(state, now, codexbar, policy).map_err(RunError::Budget)? {
        BudgetGate::Allow { .. } => Ok(None),
        BudgetGate::Block(deferral) => Ok(Some(deferral)),
    }
}

pub(super) struct VerifiedDispatch {
    pub plan: Plan,
    route: RouteDecision,
    adapters: Vec<AdapterResult>,
    herdr: HerdrSnapshot,
}

pub(super) fn verify_dispatch(
    state: &MachineState,
    sources: DispatchSources<'_>,
    policy: &PlanPolicy,
    now: &Timestamp,
    paths: &StatePaths,
) -> Result<VerifiedDispatch, RunError> {
    let fresh_herdr = sources.herdr.read_snapshot().map_err(RunError::Herdr)?;
    let mut verified = state.clone();
    let mut refreshed = BTreeMap::new();
    let mut results = Vec::new();
    for source in sources.adapters {
        let previous = state.adapter(source.adapter_id());
        let collected =
            super::inputs::collect_for_dispatch(*source, state, &fresh_herdr, policy, now)?;
        if collected.adapter() != source.adapter_id() {
            return Err(RunError::AdapterMismatch {
                expected: source.adapter_id(),
                found: collected.adapter(),
            });
        }
        let result = match previous {
            Some(previous) if skipped_only_for_poll_interval(&collected, previous) => {
                previous.clone()
            }
            _ => collected,
        };
        refreshed.insert(
            result.adapter(),
            DegradedScopes::from_adapter_result(&result),
        );
        results.push(result);
    }
    super::pr_links::project(&mut results, policy, sources.adapters);
    verified.set_live_adapters(&results);
    super::dispatch::prune_bindings(&mut verified, &fresh_herdr, now)?;
    planning::refresh_ignored(&mut verified, &fresh_herdr, paths)?;
    let route = route_for_policy(sources.codexbar, policy);
    let planned = planning::evaluate(
        &verified,
        &fresh_herdr,
        &route,
        &refreshed,
        policy,
        now,
        paths,
    )?;
    Ok(VerifiedDispatch {
        plan: planned,
        route,
        adapters: results,
        herdr: fresh_herdr,
    })
}

fn is_poll_interval_error(error: &PartialError) -> bool {
    error.scope() == &PartialErrorScope::Adapter
        && error.code().map(ErrorCode::as_str) == Some(POLL_INTERVAL_CODE)
}

fn skipped_only_for_poll_interval(collected: &AdapterResult, previous: &AdapterResult) -> bool {
    collected
        .partial_errors()
        .iter()
        .any(is_poll_interval_error)
        && collected
            .partial_errors()
            .iter()
            .filter(|error| !is_poll_interval_error(error))
            .all(|error| previous.partial_errors().contains(error))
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
            lock.save_state(state).map_err(RunError::Store)?;
        }
        WakeupOutcome::Skipped => {
            result.skipped = true;
            lock.save_state(state).map_err(RunError::Store)?;
        }
    }
    Ok(())
}
