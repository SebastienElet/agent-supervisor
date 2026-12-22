use super::{
    DegradedScopes, DispatchResult, DispatchSources, PassInputs, RunError, RunPassOptions,
    WakeupBatch, WakeupDispatcher, WakeupGate, WakeupOutcome, debounce, extract_wakeup_timestamps,
    planning, reconcile_into_state,
};
use crate::budget::{BudgetDeferral, BudgetGate, evaluate_state_budget_gate};
use crate::route::{Agent, CodexbarRunner, RouteDecision, route_with_runner};
use crate::state::Timestamp;
use crate::store::{DecisionRecord, MachineState, RunMode};
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;

pub(super) fn dispatch_deliveries(
    lock: &crate::store::RunLock,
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
            dispatcher,
            &inputs.route_decision,
            &inputs.now,
            options.policy,
            justified_pending,
        )?
    } else {
        Vec::new()
    };
    let mut result = if budget_deferral.is_some() && dispatcher.uses_webhook_for_planned_dispatch()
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
    result.wakeups =
        usize::from(!result.sent_decisions.is_empty()) + usize::from(!notifications.is_empty());
    notifications.extend(result.sent_decisions);
    result.sent_decisions = notifications;
    result.budget_deferral = budget_deferral;
    Ok(result)
}

fn dispatch_wakeups_if_allowed(
    lock: &crate::store::RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    justified_pending: &[DecisionRecord],
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<DispatchResult, RunError> {
    if let Some(result) = delivery_gate(
        state,
        inputs,
        !justified_pending.is_empty(),
        lock.paths(),
        options,
    )? {
        return Ok(result);
    }
    let mut result = DispatchResult::default();
    let (planned, route) =
        verify_dispatch(state, sources, options.planning, &inputs.now, lock.paths())?;
    if crate::control::is_paused(lock.paths()).map_err(RunError::Store)? {
        return Ok(result);
    }
    result.plan = Some(planned.clone());
    let selected: Vec<_> = planned
        .selected()
        .filter(|candidate| {
            justified_pending
                .iter()
                .any(|decision| decision.id().as_str() == candidate.id)
        })
        .take(dispatcher.batch_limit())
        .cloned()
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
    if decisions.is_empty() {
        return Ok(result);
    }
    let previous_reservations = state.planning().reservations.clone();
    let previous_executions = state.planning().executions.clone();
    let batch = WakeupBatch {
        evaluated_at: inputs.now.clone(),
        route,
        decisions: decisions.clone(),
    };
    let (outcome, receipt) = match inputs.mode {
        RunMode::Live => {
            match dispatcher.dispatch_planned(lock, state, &batch, &selected, options.planning) {
                Ok(delivery) => delivery,
                Err(error) => {
                    let rejected = matches!(
                        error,
                        RunError::WebhookRejected {
                            status_code: 300..=599
                        }
                    );
                    let failed_start = matches!(error, RunError::WakeupDispatch { .. })
                        && selected
                            .iter()
                            .all(|candidate| unsubmitted(state, candidate));
                    if rejected || failed_start {
                        state.planning_mut().reservations = previous_reservations;
                        state.planning_mut().executions = previous_executions;
                        lock.save_state(state).map_err(RunError::Store)?;
                    }
                    return Err(error);
                }
            }
        }
        RunMode::DryRun => {
            planning::reserve(state, &selected, &inputs.now, false);
            (WakeupOutcome::Sent, None)
        }
    };
    result.webhook_delivery = receipt;
    finalize_delivery(
        lock,
        state,
        &selected,
        &decisions,
        &inputs.now,
        outcome,
        previous_reservations,
        &mut result,
    )?;
    Ok(result)
}

fn unsubmitted(state: &MachineState, candidate: &crate::plan::Candidate) -> bool {
    state
        .planning()
        .executions
        .get(&candidate.work_id)
        .is_some_and(|execution| execution.decision_id == candidate.id && !execution.submitted)
}

pub(super) fn delivery_gate(
    state: &MachineState,
    inputs: &PassInputs,
    has_pending: bool,
    paths: &crate::store::StatePaths,
    options: RunPassOptions<'_>,
) -> Result<Option<DispatchResult>, RunError> {
    let mut result = DispatchResult::default();
    if !has_pending || inputs.route_decision.agent == Agent::None {
        return Ok(Some(result));
    }
    if crate::control::is_paused(paths).map_err(RunError::Store)? {
        return Ok(Some(result));
    }

    match debounce::evaluate_state_wakeup_gate(state, &inputs.now, options.policy)? {
        WakeupGate::Allow { .. } => {}
        WakeupGate::Defer(deferral) => {
            result.wakeup_deferral = Some(deferral);
            return Ok(Some(result));
        }
    }

    Ok(None)
}

pub(super) fn webhook_budget_deferral(
    state: &MachineState,
    now: &Timestamp,
    codexbar: &dyn CodexbarRunner,
    policy: Option<&crate::budget::BudgetPolicy>,
) -> Result<Option<BudgetDeferral>, RunError> {
    let Some(policy) = policy else {
        return Ok(None);
    };
    match evaluate_state_budget_gate(state, now, codexbar, policy).map_err(RunError::Budget)? {
        BudgetGate::Allow { .. } => Ok(None),
        BudgetGate::Block(deferral) => Ok(Some(deferral)),
    }
}

pub(super) fn verify_dispatch(
    state: &MachineState,
    sources: DispatchSources<'_>,
    policy: &crate::plan::PlanPolicy,
    now: &Timestamp,
    paths: &crate::store::StatePaths,
) -> Result<(crate::plan::Plan, RouteDecision), RunError> {
    let fresh_herdr = sources.herdr.read_snapshot().map_err(RunError::Herdr)?;
    let mut verified = state.clone();
    let mut refreshed = BTreeMap::new();
    for source in sources.adapters {
        let result =
            source.collect_with_previous(state.adapter(source.adapter_id()), now.clone())?;
        if result.adapter() != source.adapter_id() {
            return Err(RunError::AdapterMismatch {
                expected: source.adapter_id(),
                found: result.adapter(),
            });
        }
        refreshed.insert(
            result.adapter(),
            DegradedScopes::from_adapter_result(&result),
        );
        reconcile_into_state(&mut verified, result.adapter(), &result)?;
    }
    planning::refresh_ignored(&mut verified, &fresh_herdr, paths)?;
    let route = route_with_runner(sources.codexbar);
    let planned = planning::evaluate(&verified, &fresh_herdr, &route, &refreshed, policy, now)?;
    Ok((planned, route))
}

#[expect(
    clippy::too_many_arguments,
    reason = "delivery finalization joins the reserved batch and its durable outcome"
)]
fn finalize_delivery(
    lock: &crate::store::RunLock,
    state: &mut MachineState,
    selected: &[crate::plan::Candidate],
    decisions: &[DecisionRecord],
    now: &Timestamp,
    outcome: WakeupOutcome,
    previous_reservations: BTreeMap<String, crate::plan::Reservation>,
    result: &mut DispatchResult,
) -> Result<(), RunError> {
    match outcome {
        WakeupOutcome::Sent => {
            for decision in decisions {
                state
                    .mark_decision_sent(decision.id(), now.clone())
                    .map_err(RunError::Store)?;
                result.sent_decisions.push(decision.id().clone());
            }
            for candidate in selected {
                if let Some(reservation) = state
                    .planning_mut()
                    .reservations
                    .get_mut(&candidate.work_id)
                {
                    reservation.delivery = crate::plan::ReservationDelivery::Dispatched;
                }
            }
            state.planning_mut().wakeups = extract_wakeup_timestamps(state)?;
            lock.save_state(state).map_err(RunError::Store)?;
        }
        WakeupOutcome::Skipped => {
            result.skipped = true;
            state.planning_mut().reservations = previous_reservations;
            lock.save_state(state).map_err(RunError::Store)?;
        }
    }
    Ok(())
}
