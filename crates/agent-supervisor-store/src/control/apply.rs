use std::fs;

use agent_supervisor_domain::Timestamp;

use crate::{
    atomic_fs,
    store::{DecisionId, DecisionRecord, MachineState, StatePaths, StoreError},
};

use super::{
    ignored,
    markers::{load_request_decision, parse_operator_reason, request_files, short_sha256_hex},
    review, work_key,
};

/// Applies persisted operator control markers (`ignored/` and `relaunch/`) to `state`.
///
/// Returns the decision identifiers of relaunch requests applied so the caller can acknowledge
/// them via [`super::acknowledge`] after persisting `state`.
///
/// # Errors
/// Returns [`StoreError`] on control marker read, validation, or state transition failure.
pub fn apply(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, StoreError> {
    apply_ignored_markers(state, paths, now)?;
    let mut completed = apply_relaunch_markers(state, paths, now)?;
    review::apply_review_continuations(state, paths, now, &mut completed)?;
    Ok(completed)
}

fn apply_ignored_markers(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
) -> Result<(), StoreError> {
    let ignored_keys = ignored(paths)?;
    let ids: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| ignored_keys.contains(&work_key(event)))
        })
        .map(|decision| decision.id().clone())
        .collect();
    let reason = parse_operator_reason("Ignored by operator", "invalid operator reason")?;
    for id in ids {
        state.mark_decision_obsolete(&id, now.clone(), reason.clone())?;
    }
    Ok(())
}

fn apply_relaunch_markers(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, StoreError> {
    let mut completed = Vec::new();
    for path in request_files(&paths.relaunch_dir())? {
        let (id, decision) = load_request_decision(state, &path)?;
        let requested = fs::read_to_string(&path)
            .map_err(|source| atomic_fs::io_err("read relaunch control marker", &path, source))?;
        let requested = Timestamp::parse(requested).map_err(|_| StoreError::InvalidField {
            field: "relaunch",
            reason: "invalid request timestamp",
        })?;
        let hash = short_sha256_hex(&[id.as_str().as_bytes(), requested.as_str().as_bytes()]);
        let next_id = DecisionId::parse(format!("relaunch-{hash}"))?;
        if state.find_decision(&next_id).is_none() {
            if decision.status().is_active() {
                let reason =
                    parse_operator_reason("Relaunched by operator", "invalid operator reason")?;
                state.mark_decision_obsolete(&id, now.clone(), reason)?;
            }
            let summary = parse_operator_reason(
                format!("Operator relaunch: {}", decision.summary()),
                "invalid relaunch reason",
            )?;
            state.insert_pending_decision(DecisionRecord::new_pending(
                next_id,
                decision.kind().clone(),
                decision.event_ids().to_vec(),
                summary,
                now.clone(),
            )?)?;
        }
        completed.push(id);
    }
    Ok(completed)
}
