use crate::{
    plan::ReservationDelivery,
    run::RunError,
    state::{NonEmptyText, Timestamp},
    store::{DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunLock},
};

use super::{DispatchCommand, error, herdr};

pub(super) fn alert(
    state: &mut MachineState,
    decisions: &[DecisionRecord],
    kind: &str,
    message: &str,
    now: &Timestamp,
) -> Result<(), RunError> {
    let events = decisions
        .iter()
        .flat_map(|decision| decision.event_ids().iter().cloned())
        .collect::<Vec<_>>();
    let kind = DecisionKind::parse(kind).map_err(RunError::Store)?;
    let id = crate::run::derive_decision_id(&kind, &events).map_err(RunError::Store)?;
    if state.find_decision(&id).is_none() {
        let decision = DecisionRecord::new_pending(
            id,
            kind,
            events,
            NonEmptyText::parse(message).map_err(RunError::Validation)?,
            now.clone(),
        )
        .map_err(RunError::Store)?;
        state
            .insert_pending_decision(decision)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(super) fn recover(
    commands: &dyn DispatchCommand,
    lock: &RunLock,
    state: &mut MachineState,
    now: &Timestamp,
) -> Result<(), RunError> {
    if state.planning().executions.is_empty()
        && !state
            .planning()
            .reservations
            .values()
            .any(|reservation| reservation.delivery == ReservationDelivery::Starting)
    {
        return Ok(());
    }
    let snapshot = herdr::snapshot(commands)?;
    let incomplete: Vec<_> = state
        .planning()
        .reservations
        .values()
        .filter(|reservation| reservation.delivery == ReservationDelivery::Starting)
        .map(|reservation| {
            (
                reservation.work_id.clone(),
                reservation.candidate_id.clone(),
            )
        })
        .collect();
    for (key, candidate_id) in incomplete {
        let Some(execution) = state
            .planning()
            .executions
            .get(&key)
            .filter(|execution| execution.decision_id == candidate_id)
            .cloned()
        else {
            state.planning_mut().reservations.remove(&key);
            continue;
        };
        if !execution.submitted {
            state.planning_mut().executions.remove(&key);
            state.planning_mut().reservations.remove(&key);
            continue;
        }
        let id = DecisionId::parse(&execution.decision_id).map_err(RunError::Store)?;
        if herdr::session(&snapshot, &execution.terminal_id)
            .is_some_and(|session| session.started(&execution))
        {
            if state
                .active_decision(&id)
                .is_some_and(|decision| decision.status() == DecisionStatus::Pending)
            {
                state
                    .mark_decision_sent(&id, now.clone())
                    .map_err(RunError::Store)?;
            }
            if let Some(reservation) = state.planning_mut().reservations.get_mut(&key) {
                reservation.delivery = ReservationDelivery::Dispatched;
            }
            if let Some(execution) = state.planning_mut().executions.get_mut(&key) {
                execution.verified = true;
            }
        } else if let Some(decision) = state.find_decision(&id).cloned() {
            alert(
                state,
                &[decision],
                "dispatch_start_unverified",
                "Agent start is unverified; inspect the existing session before retrying",
                now,
            )?;
        }
    }
    observe_finishes(&snapshot, state, now)?;
    lock.save_state(state).map_err(RunError::Store)
}

fn observe_finishes(
    snapshot: &serde_json::Value,
    state: &mut MachineState,
    now: &Timestamp,
) -> Result<(), RunError> {
    let executions = state.planning().executions.clone();
    for (work, execution) in executions {
        if !execution.verified {
            continue;
        }
        let Some(session) = herdr::session(snapshot, &execution.terminal_id) else {
            continue;
        };
        if !matches!(session.status.as_str(), "done" | "idle")
            || session.completion_seq <= execution.before_completion
        {
            continue;
        }
        state
            .planning_mut()
            .step_results
            .entry(work.clone())
            .or_default()
            .insert(
                format!("steps.{}.{}.result", execution.workflow, execution.step),
                "completed".to_owned(),
            );
        if let Some(reservation) = state.planning_mut().reservations.get_mut(&work) {
            reservation.active = false;
        }
        if execution.expects_pr
            && state
                .adapters()
                .values()
                .all(|adapter| adapter.partial_errors().is_empty())
        {
            let ticket = state
                .adapters()
                .values()
                .flat_map(crate::state::AdapterResult::tickets)
                .find(|ticket| ticket.key().as_str() == work);
            let Some(ticket) = ticket else { continue };
            if ticket.has_open_pull_request()
                || !ticket.scheduling().linked_pull_requests.is_empty()
            {
                continue;
            }
            let id = DecisionId::parse(&execution.decision_id).map_err(RunError::Store)?;
            let decision = state
                .find_decision(&id)
                .cloned()
                .ok_or_else(|| error("execution has no decision"))?;
            alert(
                state,
                &[decision],
                "finished_without_pr",
                "Agent finished without the expected pull request; human intervention required",
                now,
            )?;
        }
    }
    Ok(())
}
