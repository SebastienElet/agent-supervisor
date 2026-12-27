use agent_supervisor_domain::{NonEmptyText, Timestamp, sha256};
use agent_supervisor_store::{
    derive_decision_id,
    planning::Execution,
    store::{DecisionId, DecisionKind, DecisionRecord, MachineState},
};

use crate::run::RunError;

pub(super) const START_UNVERIFIED_KIND: &str = "dispatch_start_unverified";
const START_UNVERIFIED_PREFIX: &str = "dispatch_start_unverified-";

fn start_unverified_alert_id(
    state: &MachineState,
    work: &str,
    execution: &Execution,
) -> Result<DecisionId, RunError> {
    use std::fmt::Write as _;

    let visits = state
        .planning()
        .step_visits
        .get(&format!("{work}:{}:{}", execution.workflow, execution.step))
        .copied()
        .unwrap_or(0);
    let mut payload = Vec::new();
    payload.extend_from_slice(START_UNVERIFIED_KIND.as_bytes());
    payload.push(0);
    payload.extend_from_slice(work.as_bytes());
    payload.push(0);
    payload.extend_from_slice(execution.decision_id.as_bytes());
    payload.push(0);
    payload.extend_from_slice(execution.terminal_id.as_bytes());
    payload.push(0);
    payload.extend_from_slice(execution.before_seq.to_string().as_bytes());
    payload.push(0);
    if let Some(completion) = execution.before_completion {
        payload.extend_from_slice(completion.to_string().as_bytes());
    }
    payload.push(0);
    payload.extend_from_slice(visits.to_string().as_bytes());
    let digest = sha256(&payload);
    let mut id = String::with_capacity(START_UNVERIFIED_PREFIX.len() + 32);
    id.push_str(START_UNVERIFIED_PREFIX);
    for byte in digest.iter().take(16) {
        let _ = write!(id, "{byte:02x}");
    }
    DecisionId::parse(id).map_err(RunError::Store)
}

pub fn matches_start_unverified_alert(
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
        let kind = DecisionKind::parse(START_UNVERIFIED_KIND).map_err(RunError::Store)?;
        let mut decision = DecisionRecord::new_pending(
            id,
            kind,
            origin.event_ids().to_vec(),
            NonEmptyText::parse(
                "Agent start is unverified; inspect the existing session before retrying",
            )
            .map_err(RunError::Validation)?,
            now.clone(),
        )
        .map_err(RunError::Store)?;
        if let Some(origin_context) = origin.origin_context() {
            decision
                .set_origin_context(origin_context.clone())
                .map_err(RunError::Store)?;
        }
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
