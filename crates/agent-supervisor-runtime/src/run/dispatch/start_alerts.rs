use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_store::{
    derive_decision_id,
    planning::Execution,
    store::{DecisionId, DecisionRecord, MachineState},
};

use crate::run::{RunError, build_derived_decision, hashed_decision_id};

pub(super) const START_UNVERIFIED_KIND: &str = "dispatch_start_unverified";
const START_UNVERIFIED_PREFIX: &str = "dispatch_start_unverified-";

pub(super) fn execution_alert_id(
    state: &MachineState,
    kind: &str,
    prefix: &str,
    work: &str,
    execution: &Execution,
    extra: (&str, &str),
) -> Result<DecisionId, RunError> {
    let visits = state
        .planning()
        .step_visits
        .get(&format!("{work}:{}:{}", execution.workflow, execution.step))
        .copied()
        .unwrap_or(0);
    let mut payload = Vec::new();
    for field in [
        kind,
        work,
        execution.decision_id.as_str(),
        execution.terminal_id.as_str(),
        extra.0,
        extra.1,
    ] {
        payload.extend_from_slice(field.as_bytes());
        payload.push(0);
    }
    payload.extend_from_slice(visits.to_string().as_bytes());
    hashed_decision_id(prefix, &payload)
}

fn start_unverified_alert_id(
    state: &MachineState,
    work: &str,
    execution: &Execution,
) -> Result<DecisionId, RunError> {
    let before_seq = execution.before_seq.to_string();
    let before_completion = execution
        .before_completion
        .map(|completion| completion.to_string());
    execution_alert_id(
        state,
        START_UNVERIFIED_KIND,
        START_UNVERIFIED_PREFIX,
        work,
        execution,
        (&before_seq, before_completion.as_deref().unwrap_or("")),
    )
}

pub(crate) fn matches_start_unverified_alert(
    state: &MachineState,
    work: &str,
    execution: &Execution,
    decision: &DecisionRecord,
) -> bool {
    if decision.kind().as_str() != START_UNVERIFIED_KIND {
        return false;
    }
    if start_unverified_alert_id(state, work, execution)
        .ok()
        .as_ref()
        == Some(decision.id())
    {
        return true;
    }
    let Some(origin) = DecisionId::parse(&execution.decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))
    else {
        return false;
    };
    if origin.event_ids() != decision.event_ids() {
        return false;
    }
    !decision.id().as_str().starts_with(START_UNVERIFIED_PREFIX)
        || derive_decision_id(decision.kind(), origin.event_ids())
            .ok()
            .as_ref()
            == Some(decision.id())
}

pub(super) fn alert_unverified_start(
    state: &mut MachineState,
    work: &str,
    execution: &Execution,
    origin: &DecisionRecord,
    now: &Timestamp,
) -> Result<(), RunError> {
    if state
        .decisions()
        .iter()
        .any(|decision| matches_start_unverified_alert(state, work, execution, decision))
    {
        return Ok(());
    }
    let id = start_unverified_alert_id(state, work, execution)?;
    if state.find_decision(&id).is_none() {
        let decision = build_derived_decision(
            id,
            START_UNVERIFIED_KIND,
            origin,
            "Agent start is unverified; inspect the existing session before retrying",
            now,
        )?;
        state
            .insert_pending_decision(decision)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(super) fn retire_unverified_start_alerts(
    state: &mut MachineState,
    work: &str,
    execution: &Execution,
    now: &Timestamp,
) -> Result<(), RunError> {
    let matching: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| matches_start_unverified_alert(state, work, execution, decision))
        .map(|decision| decision.id().clone())
        .collect();
    for alert_id in matching {
        state
            .mark_decision_obsolete(
                &alert_id,
                now.clone(),
                NonEmptyText::parse("Agent start verified").map_err(RunError::Validation)?,
            )
            .map_err(RunError::Store)?;
    }
    Ok(())
}
