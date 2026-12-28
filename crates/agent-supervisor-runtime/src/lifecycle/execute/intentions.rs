use agent_supervisor_domain::{
    Timestamp,
    lifecycle::{
        FencingToken, IdempotencyKey, IntentionKind, ProbeOutcome, ProbeResolution,
        SessionLifecycle, WorkItemCommand, WorkItemId,
    },
};
use agent_supervisor_store::{
    lifecycle::IntentionTarget,
    store::{MachineState, RunLock},
};

use super::{
    ExecutedItemOutcome, LifecyclePassConfig,
    finalize::{absorb_probe_evidence, finalize_cleanup_outcome, finalize_launch_outcome},
};
use crate::lifecycle::{
    observe::default_github_branch,
    ports::{
        CleanupEffectRequest, LaunchEffectRequest, LifecycleExecutionPort, ProbeRequest,
        parse_non_empty,
    },
};

#[expect(
    clippy::too_many_arguments,
    reason = "registers durable pending intention and persists state before external dispatch"
)]
pub(super) fn register_and_dispatch(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    kind: IntentionKind,
    target: IntentionTarget,
    port: &dyn LifecycleExecutionPort,
    config: &LifecyclePassConfig,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    let branch = target
        .branch
        .clone()
        .unwrap_or_else(|| default_github_branch(work_item_id));
    let intention = match state.lifecycles_mut().register_pending_intention(
        work_item_id,
        kind,
        config.owner.clone(),
        target,
        now.clone(),
        config.lease_ttl_secs,
    ) {
        Ok(intention) => intention,
        Err(err) => {
            return ExecutedItemOutcome::Failed {
                work_item_id: work_item_id.clone(),
                error: err.to_string(),
            };
        }
    };
    if let Err(err) = lock.save_state(state) {
        return ExecutedItemOutcome::Failed {
            work_item_id: work_item_id.clone(),
            error: err.to_string(),
        };
    }
    dispatch_pending_intention(
        lock,
        state,
        work_item_id,
        command,
        intention.idempotency_key().clone(),
        kind,
        intention.fencing_token(),
        &branch,
        port,
        now,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "transitions pending intention through probe, dispatch, and confirmation atomically"
)]
pub(super) fn dispatch_pending_intention(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    idempotency_key: IdempotencyKey,
    kind: IntentionKind,
    fencing_token: FencingToken,
    branch: &str,
    port: &dyn LifecycleExecutionPort,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    let target = state
        .lifecycles()
        .outbox_entry(&idempotency_key)
        .map(|entry| entry.target.clone())
        .unwrap_or_default();
    if let Some(short_circuit) = pre_dispatch_probe(
        lock,
        state,
        work_item_id,
        &command,
        &idempotency_key,
        kind,
        fencing_token,
        &target,
        port,
        now,
    ) {
        return short_circuit;
    }

    if let Err(err) = state.lifecycles_mut().mark_intention_dispatched(
        work_item_id,
        fencing_token,
        None,
        now.clone(),
    ) {
        return ExecutedItemOutcome::Failed {
            work_item_id: work_item_id.clone(),
            error: err.to_string(),
        };
    }
    if matches!(
        kind,
        IntentionKind::StartSession | IntentionKind::ResumeSession
    ) && let Some(entry) = state.lifecycles_mut().get_mut(work_item_id)
    {
        entry.lifecycle.set_session(SessionLifecycle::Starting {
            started_at: now.clone(),
            terminal_id: target.terminal_id.clone(),
        });
    }
    if let Err(err) = lock.save_state(state) {
        return ExecutedItemOutcome::Failed {
            work_item_id: work_item_id.clone(),
            error: err.to_string(),
        };
    }

    invoke_dispatched_effect(
        lock,
        state,
        work_item_id,
        command,
        idempotency_key,
        kind,
        fencing_token,
        branch,
        target,
        port,
        now,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "probes external reality before committing a pending intention dispatch"
)]
fn pre_dispatch_probe(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: &WorkItemCommand,
    idempotency_key: &IdempotencyKey,
    kind: IntentionKind,
    fencing_token: FencingToken,
    target: &IntentionTarget,
    port: &dyn LifecycleExecutionPort,
    now: &Timestamp,
) -> Option<ExecutedItemOutcome> {
    let pre_probe = port.probe_external(&ProbeRequest {
        work_item_id: work_item_id.clone(),
        idempotency_key: idempotency_key.clone(),
        kind,
        fencing_token,
        target: target.clone(),
    });
    match pre_probe.outcome {
        ProbeOutcome::EffectObserved => {
            if let Err(err) = state.lifecycles_mut().mark_intention_dispatched(
                work_item_id,
                fencing_token,
                None,
                now.clone(),
            ) {
                return Some(ExecutedItemOutcome::Failed {
                    work_item_id: work_item_id.clone(),
                    error: err.to_string(),
                });
            }
            if let Err(err) =
                state
                    .lifecycles_mut()
                    .confirm_intention(work_item_id, fencing_token, now.clone())
            {
                return Some(ExecutedItemOutcome::Failed {
                    work_item_id: work_item_id.clone(),
                    error: err.to_string(),
                });
            }
            absorb_probe_evidence(state, work_item_id, kind, &pre_probe, now);
            let _ = state.lifecycles_mut().clear_confirmed_intention(
                work_item_id,
                fencing_token,
                now.clone(),
            );
            let _ = lock.save_state(state);
            Some(ExecutedItemOutcome::Reconciled {
                work_item_id: work_item_id.clone(),
                command: command.clone(),
                intention_key: Some(idempotency_key.clone()),
                fencing_token: Some(fencing_token),
                external_effect_attempted: false,
            })
        }
        ProbeOutcome::StillUnknown { .. } => {
            let reason = parse_non_empty(
                "external pre-dispatch probe inconclusive; deferring until verified",
                "probe inconclusive",
            );
            let _ = state.lifecycles_mut().mark_intention_uncertain(
                work_item_id,
                fencing_token,
                reason,
                now.clone(),
            );
            let _ = lock.save_state(state);
            Some(ExecutedItemOutcome::Reconciled {
                work_item_id: work_item_id.clone(),
                command: command.clone(),
                intention_key: Some(idempotency_key.clone()),
                fencing_token: Some(fencing_token),
                external_effect_attempted: false,
            })
        }
        ProbeOutcome::EffectConfirmedAbsent => None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "invokes the external port for a dispatched intention and finalizes state"
)]
fn invoke_dispatched_effect(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    idempotency_key: IdempotencyKey,
    kind: IntentionKind,
    fencing_token: FencingToken,
    branch: &str,
    target: IntentionTarget,
    port: &dyn LifecycleExecutionPort,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    match kind {
        IntentionKind::StartSession | IntentionKind::ResumeSession => {
            let effective_branch = target
                .branch
                .clone()
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| {
                    if branch.is_empty() {
                        default_github_branch(work_item_id)
                    } else {
                        branch.to_owned()
                    }
                });
            let outcome = port.execute_launch(&LaunchEffectRequest {
                work_item_id: work_item_id.clone(),
                idempotency_key: idempotency_key.clone(),
                kind,
                fencing_token,
                branch: effective_branch,
                target,
            });
            finalize_launch_outcome(
                lock,
                state,
                work_item_id,
                command,
                idempotency_key,
                fencing_token,
                outcome,
                now,
            )
        }
        IntentionKind::CleanupWorkspace => {
            let Some(terminal_id) = target.terminal_id.clone().or_else(|| {
                state
                    .lifecycles()
                    .get(work_item_id)
                    .and_then(|entry| entry.lifecycle.session().terminal_id().cloned())
            }) else {
                let reason =
                    parse_non_empty("cleanup intention missing terminal_id", "missing terminal");
                let _ = state.lifecycles_mut().mark_intention_uncertain(
                    work_item_id,
                    fencing_token,
                    reason.clone(),
                    now.clone(),
                );
                let _ = lock.save_state(state);
                return ExecutedItemOutcome::Failed {
                    work_item_id: work_item_id.clone(),
                    error: reason.to_string(),
                };
            };
            let outcome = port.execute_cleanup(&CleanupEffectRequest {
                work_item_id: work_item_id.clone(),
                idempotency_key: idempotency_key.clone(),
                fencing_token,
                terminal_id,
                target,
            });
            finalize_cleanup_outcome(
                lock,
                state,
                work_item_id,
                command,
                idempotency_key,
                fencing_token,
                outcome,
                now,
            )
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "executes external probe and resolves uncertain intention atomically"
)]
pub(super) fn execute_probe_uncertain(
    lock: &RunLock,
    state: &mut MachineState,
    work_item_id: &WorkItemId,
    command: WorkItemCommand,
    idempotency_key: IdempotencyKey,
    kind: IntentionKind,
    fencing_token: FencingToken,
    port: &dyn LifecycleExecutionPort,
    now: &Timestamp,
) -> ExecutedItemOutcome {
    let target = state
        .lifecycles()
        .outbox_entry(&idempotency_key)
        .map(|entry| entry.target.clone())
        .unwrap_or_default();
    let probe = port.probe_external(&ProbeRequest {
        work_item_id: work_item_id.clone(),
        idempotency_key: idempotency_key.clone(),
        kind,
        fencing_token,
        target,
    });
    let resolution = match state.lifecycles_mut().resolve_uncertain_intention(
        work_item_id,
        fencing_token,
        &probe.outcome,
        now.clone(),
    ) {
        Ok(resolution) => resolution,
        Err(err) => {
            return ExecutedItemOutcome::Failed {
                work_item_id: work_item_id.clone(),
                error: err.to_string(),
            };
        }
    };
    if resolution == ProbeResolution::Confirmed {
        absorb_probe_evidence(state, work_item_id, kind, &probe, now);
        let _ = state.lifecycles_mut().clear_confirmed_intention(
            work_item_id,
            fencing_token,
            now.clone(),
        );
    } else if resolution == ProbeResolution::ClearedForReemission
        && let Some(entry) = state.lifecycles_mut().get_mut(work_item_id)
        && let SessionLifecycle::Starting { terminal_id, .. } = entry.lifecycle.session().clone()
    {
        let reset = match kind {
            IntentionKind::StartSession => SessionLifecycle::None,
            IntentionKind::ResumeSession => SessionLifecycle::Lost {
                terminal_id,
                lost_at: now.clone(),
                reason: parse_non_empty(
                    "uncertain resume confirmed absent",
                    "resume confirmed absent",
                ),
            },
            IntentionKind::CleanupWorkspace => entry.lifecycle.session().clone(),
        };
        entry.lifecycle.set_session(reset);
    }
    if let Err(err) = lock.save_state(state) {
        return ExecutedItemOutcome::Failed {
            work_item_id: work_item_id.clone(),
            error: err.to_string(),
        };
    }
    ExecutedItemOutcome::Reconciled {
        work_item_id: work_item_id.clone(),
        command,
        intention_key: Some(idempotency_key),
        fencing_token: Some(fencing_token),
        external_effect_attempted: false,
    }
}
