mod collisions;
mod finishes;
mod prune;
mod retained;
mod steps;
mod submissions;

pub(super) use collisions::reconcile_worktree_collisions;
pub(in crate::run) use finishes::has_confirmed_missing_pr;
use finishes::observe_finishes;
pub(in crate::run) use prune::prune_bindings;
pub(super) use prune::{prune, prune_dispatch_snapshot};
use retained::{has_retained_cleanup_executions, observe_retained_finishes};
pub(super) use steps::{record_human_steps, silence_waits};
pub(super) use submissions::{
    AGENT_START_NOT_READY_PREFIX, MISSING_BASE_COMMIT_PREFIX, STALE_CHECKOUT_PREFIX,
    has_unverified_submission, park_decision_for_human, park_decision_for_human_with_collision,
    park_incompatible_session_profile, record_submission, session_profile_compatible,
    stamp_launch_origin_context, verify_submission,
};
pub(in crate::run) use submissions::{
    WORKTREE_COLLISION_PREFIX, WORKTREE_DISPATCH_CONFLICT_PREFIX, is_dispatch_human_wait,
};

use std::{collections::BTreeSet, num::NonZeroU32};

use agent_supervisor_domain::{HerdrRuntime, NonEmptyText, Timestamp};
use agent_supervisor_process::herdr::HerdrControlPort;
use agent_supervisor_store::{
    derive_decision_id,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState,
        RunLock,
    },
};

use super::{
    error, herdr,
    start_alerts::{alert_unverified_start, retire_unverified_start_alerts},
};
use crate::run::RunError;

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
    let id = derive_decision_id(&kind, &events).map_err(RunError::Store)?;
    if state.find_decision(&id).is_none() {
        let mut decision = DecisionRecord::new_pending(
            id,
            kind,
            events,
            NonEmptyText::parse(message).map_err(RunError::Validation)?,
            now.clone(),
        )
        .map_err(RunError::Store)?;
        let contexts: BTreeSet<_> = decisions
            .iter()
            .filter_map(DecisionRecord::origin_context)
            .cloned()
            .collect();
        if !decisions.is_empty()
            && decisions
                .iter()
                .all(|decision| decision.origin_context().is_some())
            && contexts.len() == 1
            && let Some(origin_context) = contexts.into_iter().next()
        {
            decision
                .set_origin_context(origin_context)
                .map_err(RunError::Store)?;
        }
        state
            .insert_pending_decision(decision)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(super) fn recover_for_runtime(
    herdr: &dyn HerdrControlPort,
    runtime: HerdrRuntime,
    lock: &RunLock,
    state: &mut MachineState,
    now: &Timestamp,
    confirm_secs: NonZeroU32,
) -> Result<(), RunError> {
    let has_executions = state
        .planning()
        .executions
        .values()
        .any(|execution| execution.runtime == runtime);
    if !has_executions && !has_retained_cleanup_executions(state, Some(runtime)) {
        return Ok(());
    }
    let before = serde_json::to_vec(state).ok();
    let snapshot = herdr.snapshot().map_err(error)?;
    prune(state, now, Some(runtime), |terminal| {
        herdr::session_status(&snapshot, terminal)
    })?;
    let incomplete = state.planning().executions.clone();
    for (key, execution) in incomplete {
        if execution.verified || execution.runtime != runtime {
            continue;
        }
        let id = DecisionId::parse(&execution.decision_id).map_err(RunError::Store)?;
        if !state.planning().unconfirmed_entry_skills.contains(&key)
            && herdr::session(&snapshot, &execution.terminal_id)
                .is_some_and(|session| session.started(&execution))
        {
            if state
                .active_decision(&id)
                .is_some_and(|decision| decision.status() == DecisionStatus::Pending)
            {
                state
                    .mark_decision_sent_via(&id, now.clone(), DeliveryChannel::Direct)
                    .map_err(RunError::Store)?;
            } else if state.active_decision(&id).is_some() {
                state
                    .verify_direct_submission(&id)
                    .map_err(RunError::Store)?;
            }
            if let Some(execution) = state.planning_mut().executions.get_mut(&key) {
                execution.verified = true;
            }
            retire_unverified_start_alerts(state, &key, &execution, now)?;
        } else if let Some(decision) = state.find_decision(&id).cloned() {
            alert_unverified_start(state, &key, &execution, &decision, now)?;
        }
    }
    observe_finishes(&snapshot, state, now, confirm_secs, Some(runtime))?;
    observe_retained_finishes(&snapshot, state, now, confirm_secs, Some(runtime));
    prune(state, now, Some(runtime), |terminal| {
        herdr::session_status(&snapshot, terminal)
    })?;
    if before.is_none() || serde_json::to_vec(state).ok() != before {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(())
}
