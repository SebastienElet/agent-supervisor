use std::collections::BTreeSet;

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_store::{
    planning::ReservationDelivery,
    store::{DecisionId, DecisionRecord, DecisionStatus, MachineState, RunLock},
};

use crate::run::{RunError, WakeupBatch, WakeupOutcome};

pub(in crate::run) const INCOMPATIBLE_SESSION_PROFILE_REASON: &str =
    "existing session profile is incompatible or unverified; human review required";
pub(in crate::run) const WORKTREE_COLLISION_PREFIX: &str = "colliding worktree checkout ";

pub(in crate::run::dispatch) fn has_unverified_submission(
    state: &MachineState,
    candidate: &agent_supervisor_planning::Candidate,
    terminal_id: &str,
) -> bool {
    let decision_unverified = DecisionId::parse(&candidate.id)
        .ok()
        .and_then(|id| state.active_decision(&id))
        .is_some_and(DecisionRecord::has_unverified_direct_submission);
    let execution_unverified = state
        .planning()
        .executions
        .get(&candidate.work_id)
        .is_some_and(|execution| {
            execution.terminal_id == terminal_id && execution.submitted && !execution.verified
        });
    decision_unverified || execution_unverified
}

pub(in crate::run::dispatch) fn record_submission(
    state: &mut MachineState,
    candidate_id: &str,
) -> Result<(), RunError> {
    if let Ok(id) = DecisionId::parse(candidate_id)
        && state.active_decision(&id).is_some()
    {
        state
            .record_direct_submission(&id)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(in crate::run::dispatch) fn verify_submission(
    state: &mut MachineState,
    candidate_id: &str,
) -> Result<(), RunError> {
    if let Ok(id) = DecisionId::parse(candidate_id)
        && state.active_decision(&id).is_some()
    {
        state
            .verify_direct_submission(&id)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(in crate::run::dispatch) fn stamp_launch_origin_context(
    state: &mut MachineState,
    candidate: &agent_supervisor_planning::Candidate,
    entry: &crate::run::dispatch::DispatchRepository,
) -> Result<(), RunError> {
    if let Ok(origin_id) = DecisionId::parse(&candidate.id)
        && state
            .active_decision(&origin_id)
            .is_some_and(|decision| decision.origin_context().is_none())
        && let Ok(context) = NonEmptyText::parse(entry.context.as_str())
    {
        state
            .set_decision_origin_context(&origin_id, context)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(in crate::run) fn is_dispatch_human_wait(decision: &DecisionRecord) -> bool {
    decision.status() == DecisionStatus::AwaitingHuman
        && decision
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .is_some_and(|reason| {
                reason.as_str() == INCOMPATIBLE_SESSION_PROFILE_REASON
                    || reason.as_str().starts_with(WORKTREE_COLLISION_PREFIX)
            })
}

pub(in crate::run::dispatch) fn session_profile_compatible(
    state: &MachineState,
    candidate: &agent_supervisor_planning::Candidate,
    existing: Option<&crate::run::dispatch::Session>,
    profile: Option<&agent_supervisor_config::ResolvedProfile>,
) -> bool {
    let Some(session) = existing.filter(|session| session.agent.is_some()) else {
        return true;
    };
    let previous = state.planning().executions.get(&candidate.work_id);
    let original = previous.filter(|execution| execution.terminal_id == session.terminal_id);
    !((profile.is_some()
        || previous.is_some_and(|execution| execution.profile.is_some())
        || state.planning().profiled_work.contains(&candidate.work_id))
        && original.is_none_or(|execution| execution.profile.as_ref() != profile))
}

pub(in crate::run::dispatch) fn park_incompatible_session_profile(
    lock: &RunLock,
    state: &mut MachineState,
    batch: &WakeupBatch,
    candidate: &agent_supervisor_planning::Candidate,
) -> Result<WakeupOutcome, RunError> {
    park_decision_for_human(
        lock,
        state,
        batch,
        candidate,
        INCOMPATIBLE_SESSION_PROFILE_REASON,
    )
}

pub(in crate::run::dispatch) fn park_decision_for_human(
    lock: &RunLock,
    state: &mut MachineState,
    batch: &WakeupBatch,
    candidate: &agent_supervisor_planning::Candidate,
    reason: &str,
) -> Result<WakeupOutcome, RunError> {
    let reason = NonEmptyText::parse(reason).map_err(RunError::Validation)?;
    let mut targets: Vec<DecisionId> = batch
        .decisions
        .iter()
        .map(|decision| decision.id().clone())
        .collect();
    if let Ok(candidate_id) = DecisionId::parse(&candidate.id)
        && !targets.contains(&candidate_id)
    {
        targets.push(candidate_id);
    }
    for id in targets {
        if state.active_decision(&id).is_some_and(|decision| {
            matches!(
                decision.status(),
                DecisionStatus::Pending | DecisionStatus::Sent
            )
        }) {
            state
                .await_decision_human(&id, batch.evaluated_at.clone(), reason.clone())
                .map_err(RunError::Store)?;
            state.planning_mut().retry_after.remove(id.as_str());
        }
    }
    lock.save_state(state).map_err(RunError::Store)?;
    Ok(WakeupOutcome::Skipped)
}

pub(super) fn reconcile_legacy_reservations(
    state: &mut MachineState,
    now: &Timestamp,
    dead_works: &BTreeSet<String>,
    retired: &mut Vec<DecisionId>,
) -> Result<(), RunError> {
    let legacy = std::mem::take(&mut state.planning_mut().reservations);
    for reservation in legacy.values() {
        if state
            .planning()
            .executions
            .contains_key(&reservation.work_id)
            || dead_works.contains(&reservation.work_id)
        {
            continue;
        }
        let Ok(id) = DecisionId::parse(&reservation.candidate_id) else {
            continue;
        };
        if reservation.delivery == ReservationDelivery::Starting {
            if state.active_decision(&id).is_some_and(|decision| {
                matches!(
                    decision.status(),
                    DecisionStatus::Pending | DecisionStatus::Sent
                )
            }) {
                state
                    .await_decision_human(
                        &id,
                        now.clone(),
                        NonEmptyText::parse(
                            "Unresolved starting reservation; previous delivery result is uncertain; inspect existing session or pull request before relaunch",
                        )
                        .map_err(RunError::Validation)?,
                    )
                    .map_err(RunError::Store)?;
                state.planning_mut().retry_after.remove(id.as_str());
            }
            continue;
        }
        if reservation.active
            && state
                .active_decision(&id)
                .is_some_and(|decision| decision.status() != DecisionStatus::Pending)
            && !retired.contains(&id)
        {
            retired.push(id);
        }
    }
    Ok(())
}
