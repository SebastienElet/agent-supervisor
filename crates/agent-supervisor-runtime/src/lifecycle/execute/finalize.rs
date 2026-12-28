use agent_supervisor_domain::{
    NonEmptyText, Timestamp,
    lifecycle::{
        EscalationResolution, FencingToken, IdempotencyKey, IntentionKind, ObservedSession,
        WorkItemCommand, WorkItemId,
    },
};
use agent_supervisor_store::{
    lifecycle::{LifecycleEntry, LifecycleStoreError},
    store::{DecisionId, DecisionStatus, MachineState, RunLock},
};

use super::ExecutedItemOutcome;
use crate::lifecycle::{
    observe::absorb_observed_pull_request,
    ports::{CleanupEffectOutcome, ExternalProbeResult, LaunchEffectOutcome, parse_non_empty},
};

pub(super) fn execute_local_state_command(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    decision_id: Option<&str>,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    match &command {
        WorkItemCommand::EscalateToHuman { reason, question } => {
            if let Some(entry) = state.lifecycles_mut().get_mut(work_item_id) {
                entry
                    .lifecycle
                    .escalate_to_human(reason.clone(), question.clone(), now.clone());
                entry.updated_at = now.clone();
            }
            park_linked_decision(state, decision_id, &question.to_string(), now);
            save_or_reconcile(lock, state, work_item_id, command, None, false)
        }
        WorkItemCommand::ResolveObsoleteEscalation { proof } => {
            let resolution = EscalationResolution::ProvenObsolete {
                proof: proof.clone(),
                verified_at: now.clone(),
            };
            apply_local_entry_update(lock, state, work_item_id, command, now, |entry| {
                entry.lifecycle.resolve_human_escalation(&resolution)
            })
        }
        WorkItemCommand::ConfirmSessionCompletion {
            terminal_id,
            completion_seq,
        } => {
            let terminal_id = terminal_id.clone();
            let completion_seq = *completion_seq;
            apply_local_entry_update(lock, state, work_item_id, command, now, |entry| {
                entry.lifecycle.confirm_session_completion(
                    &terminal_id,
                    completion_seq,
                    now.clone(),
                )
            })
        }
        WorkItemCommand::Suspend { .. }
        | WorkItemCommand::NoOp { .. }
        | WorkItemCommand::AwaitHuman { .. }
        | WorkItemCommand::ProbeUncertainIntention { .. }
        | WorkItemCommand::DispatchPendingIntention { .. }
        | WorkItemCommand::StartSession
        | WorkItemCommand::ResumeSession
        | WorkItemCommand::CleanupWorkspace { .. } => {
            reconciled_outcome(work_item_id, command, None, false)
        }
    }
}

fn apply_local_entry_update<E: Into<LifecycleStoreError>>(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    now: &Timestamp,
    update: impl FnOnce(&mut LifecycleEntry) -> Result<(), E>,
) -> ExecutedItemOutcome {
    let result = state
        .lifecycles_mut()
        .get_mut(work_item_id)
        .ok_or_else(|| LifecycleStoreError::NotFound {
            id: work_item_id.clone(),
        })
        .and_then(|entry| {
            update(entry).map_err(Into::into)?;
            entry.updated_at = now.clone();
            Ok(())
        });
    if let Err(err) = result {
        return ExecutedItemOutcome::Failed {
            work_item_id: work_item_id.clone(),
            error: err.to_string(),
        };
    }
    save_or_reconcile(lock, state, work_item_id, command, None, false)
}

pub(super) fn reconciled_outcome(
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    intention: Option<(IdempotencyKey, FencingToken)>,
    external_effect_attempted: bool,
) -> ExecutedItemOutcome {
    let (intention_key, fencing_token) = match intention {
        Some((key, token)) => (Some(key), Some(token)),
        None => (None, None),
    };
    ExecutedItemOutcome::Reconciled {
        work_item_id: work_item_id.clone(),
        command,
        intention_key,
        fencing_token,
        external_effect_attempted,
    }
}

pub(super) fn save_or_reconcile(
    lock: &RunLock,
    state: &MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    intention: Option<(IdempotencyKey, FencingToken)>,
    external_effect_attempted: bool,
) -> ExecutedItemOutcome {
    if let Err(err) = lock.save_state(state) {
        return ExecutedItemOutcome::Failed {
            work_item_id: work_item_id.clone(),
            error: err.to_string(),
        };
    }
    reconciled_outcome(work_item_id, command, intention, external_effect_attempted)
}

#[expect(
    clippy::too_many_arguments,
    reason = "marks an intention uncertain, persists state, and returns a reconciled outcome"
)]
pub(super) fn mark_uncertain_and_reconcile(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    idempotency_key: IdempotencyKey,
    fencing_token: FencingToken,
    reason: NonEmptyText,
    external_effect_attempted: bool,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    let _ = state.lifecycles_mut().mark_intention_uncertain(
        work_item_id,
        fencing_token,
        reason,
        now.clone(),
    );
    let _ = lock.save_state(state);
    reconciled_outcome(
        work_item_id,
        command,
        Some((idempotency_key, fencing_token)),
        external_effect_attempted,
    )
}

pub(super) fn mark_uncertain_and_fail(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    fencing_token: FencingToken,
    reason: NonEmptyText,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    let error = reason.to_string();
    let _ = state.lifecycles_mut().mark_intention_uncertain(
        work_item_id,
        fencing_token,
        reason,
        now.clone(),
    );
    let _ = lock.save_state(state);
    ExecutedItemOutcome::Failed {
        work_item_id: work_item_id.clone(),
        error,
    }
}

fn confirm_and_clear_intention(
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    fencing_token: FencingToken,
    now: &Timestamp,
) {
    let _ = state
        .lifecycles_mut()
        .confirm_intention(work_item_id, fencing_token, now.clone());
    let _ =
        state
            .lifecycles_mut()
            .clear_confirmed_intention(work_item_id, fencing_token, now.clone());
}

fn park_linked_decision(
    state: &mut MachineState,
    decision_id: Option<&str>,
    question: &str,
    now: &Timestamp,
) {
    let Some(raw_id) = decision_id else {
        return;
    };
    let Ok(id) = DecisionId::parse(raw_id) else {
        return;
    };
    if state.active_decision(&id).is_some_and(|decision| {
        matches!(
            decision.status(),
            DecisionStatus::Pending | DecisionStatus::Sent
        )
    }) {
        let reason = parse_non_empty(question, "human escalation required");
        let _ = state.await_decision_human(&id, now.clone(), reason);
        state.planning_mut().retry_after.remove(id.as_str());
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "finalizes launch result into aggregate session, outbox, and atomic store"
)]
pub(super) fn finalize_launch_outcome(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    idempotency_key: IdempotencyKey,
    fencing_token: FencingToken,
    outcome: LaunchEffectOutcome,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    match outcome {
        LaunchEffectOutcome::Started {
            terminal_id,
            session_id,
            status,
            completion_seq,
            ..
        } => {
            if let Some(entry) = state.lifecycles_mut().get_mut(work_item_id) {
                let next_session = entry.lifecycle.session().observe_live_turn(
                    terminal_id,
                    session_id,
                    status,
                    completion_seq,
                    now.clone(),
                );
                entry.lifecycle.set_session(next_session);
            }
            confirm_and_clear_intention(state, work_item_id, fencing_token, now);
            save_or_reconcile(
                lock,
                state,
                work_item_id,
                command,
                Some((idempotency_key, fencing_token)),
                true,
            )
        }
        LaunchEffectOutcome::Uncertain { reason, .. } => mark_uncertain_and_reconcile(
            lock,
            state,
            work_item_id,
            command,
            idempotency_key,
            fencing_token,
            reason,
            true,
            now,
        ),
        LaunchEffectOutcome::FailedBeforeEffect { reason } => {
            mark_uncertain_and_fail(lock, state, work_item_id, fencing_token, reason, now)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "finalizes cleanup outcome into aggregate and atomic store"
)]
pub(super) fn finalize_cleanup_outcome(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    idempotency_key: IdempotencyKey,
    fencing_token: FencingToken,
    outcome: CleanupEffectOutcome,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    match outcome {
        CleanupEffectOutcome::Removed => {
            confirm_and_clear_intention(state, work_item_id, fencing_token, now);
            let _ = lock.save_state(state);
            reconciled_outcome(
                work_item_id,
                command,
                Some((idempotency_key, fencing_token)),
                true,
            )
        }
        CleanupEffectOutcome::Uncertain { reason } => mark_uncertain_and_reconcile(
            lock,
            state,
            work_item_id,
            command,
            idempotency_key,
            fencing_token,
            reason,
            true,
            now,
        ),
    }
}

pub(super) fn absorb_probe_evidence(
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    kind: IntentionKind,
    probe: &ExternalProbeResult,
    now: &Timestamp,
) {
    let Some(entry) = state.lifecycles_mut().get_mut(work_item_id) else {
        return;
    };
    if let Some(pr) = &probe.observed_pr {
        absorb_observed_pull_request(entry, pr);
    }
    if let (
        Some(ObservedSession::Live {
            terminal_id,
            session_id,
            status,
            completion_seq,
        }),
        IntentionKind::StartSession | IntentionKind::ResumeSession,
    ) = (&probe.observed_session, kind)
    {
        let next = entry.lifecycle.session().observe_live_turn(
            terminal_id.clone(),
            session_id.clone(),
            *status,
            *completion_seq,
            now.clone(),
        );
        entry.lifecycle.set_session(next);
    }
    entry.updated_at = now.clone();
}
