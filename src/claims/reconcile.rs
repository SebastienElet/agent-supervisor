use crate::{
    state::{NonEmptyText, Timestamp},
    store::{
        DecisionId, DecisionRecord, DecisionStatus, HandledRecord, MachineState, RunLock,
        StoreError,
    },
};

use super::{
    ActionTrace, ClaimError, ClaimLease, ClaimNumber, ClaimStore, Clock, store::read_handled_record,
};

pub trait TraceProbe {
    /// Searches external systems for evidence that `decision` was already acted upon during or
    /// before `expired_lease`.
    ///
    /// # Errors
    /// Returns [`ClaimError::TraceProbeFailed`] if probing cannot produce a reliable answer.
    fn find_traces(
        &self,
        decision: &DecisionRecord,
        expired_lease: &ClaimLease,
    ) -> Result<Vec<ActionTrace>, ClaimError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    NoClaim,
    ActiveLease {
        lease: ClaimLease,
        synced_to_claimed: bool,
    },
    CompletedFromHandledRecord {
        record: HandledRecord,
        released_lease: bool,
    },
    RecoveredHandledFromTraces {
        expired_lease: ClaimLease,
        traces: Vec<ActionTrace>,
        record: HandledRecord,
    },
    RequeuedPending {
        expired_lease: ClaimLease,
        next_claim_number: ClaimNumber,
    },
    AlreadyTerminal {
        status: DecisionStatus,
    },
}

impl ReconcileOutcome {
    /// Returns `true` only when no valid lease or handled completion blocks dispatch.
    #[must_use]
    pub const fn allows_dispatch(&self) -> bool {
        matches!(self, Self::NoClaim | Self::RequeuedPending { .. })
    }
}

/// Reconciles `decision_id` in `state` against `claims/` and `handled/` under `lock`.
///
/// # Errors
/// Returns [`ClaimError`] if state mode mismatches, timestamps regress, lease integrity fails,
/// trace probing fails, or persistence fails.
pub fn reconcile_decision(
    lock: &RunLock,
    state: &mut MachineState,
    decision_id: &DecisionId,
    clock: &impl Clock,
    probe: &impl TraceProbe,
) -> Result<ReconcileOutcome, ClaimError> {
    if state.mode() != lock.mode() {
        return Err(ClaimError::Store(StoreError::ModeMismatch {
            expected: lock.mode(),
            found: state.mode(),
        }));
    }

    let claims = ClaimStore::new(lock.paths().clone());
    let now = clock.now()?;

    if let Some(historical) = state.historical_decision(decision_id) {
        let status = historical.status();
        if status == DecisionStatus::Handled {
            let _ = claims.remove_lease_if_handled(decision_id)?;
        }
        return Ok(ReconcileOutcome::AlreadyTerminal { status });
    }

    let Some(decision) = state.active_decision(decision_id).cloned() else {
        return Err(ClaimError::Store(StoreError::DecisionNotFound {
            id: decision_id.to_string(),
        }));
    };

    if now < *decision.updated_at() {
        return Err(ClaimError::ClockRegression {
            previous: decision.updated_at().clone(),
            now,
        });
    }

    if let Some(record) = read_handled_record(lock.paths(), decision_id)? {
        return complete_from_handled_record(lock, state, &claims, &decision, record, now);
    }

    let Some(lease) = claims.read_lease(decision_id)? else {
        return Ok(ReconcileOutcome::NoClaim);
    };

    if decision.status() == DecisionStatus::Pending {
        return reconcile_pending_with_lease(&claims, &decision, lease, &now);
    }

    validate_lease_against_decision(&decision, &lease)?;

    if lease.is_valid_at(&now) {
        let sync_at = monotonic_claim_sync_time(&decision, &lease, &now);
        return sync_active_lease(lock, state, &decision, lease, sync_at);
    }

    reconcile_expired_lease(lock, state, &claims, &decision, lease, now, probe)
}

fn complete_from_handled_record(
    lock: &RunLock,
    state: &mut MachineState,
    claims: &ClaimStore,
    decision: &DecisionRecord,
    record: HandledRecord,
    now: Timestamp,
) -> Result<ReconcileOutcome, ClaimError> {
    let decision_id = decision.id();
    if decision.status() == DecisionStatus::Pending {
        return Err(ClaimError::LeaseIntegrityMismatch {
            decision_id: decision_id.clone(),
            reason: "handled record exists for a pending decision",
        });
    }
    let mut next_state = state.clone();
    next_state.mark_decision_handled(
        decision_id,
        now,
        record.claim_number(),
        record.summary().cloned(),
    )?;
    lock.save_state(&next_state)?;
    *state = next_state;
    let released_lease = claims.remove_lease_if_handled(decision_id)?;
    Ok(ReconcileOutcome::CompletedFromHandledRecord {
        record,
        released_lease,
    })
}

fn reconcile_pending_with_lease(
    claims: &ClaimStore,
    decision: &DecisionRecord,
    lease: ClaimLease,
    now: &Timestamp,
) -> Result<ReconcileOutcome, ClaimError> {
    if lease.is_expired_at(now)
        && decision.last_claim_number() == Some(lease.claim_number().as_non_zero())
    {
        let next_claim_number = lease.claim_number().next()?;
        let _ = claims.remove_matching_lease(&lease)?;
        return Ok(ReconcileOutcome::RequeuedPending {
            expired_lease: lease,
            next_claim_number,
        });
    }
    Err(ClaimError::LeaseIntegrityMismatch {
        decision_id: decision.id().clone(),
        reason: "unexpected lease file exists for pending decision",
    })
}

fn sync_active_lease(
    lock: &RunLock,
    state: &mut MachineState,
    decision: &DecisionRecord,
    lease: ClaimLease,
    sync_at: Timestamp,
) -> Result<ReconcileOutcome, ClaimError> {
    if decision.status() == DecisionStatus::Sent {
        let mut next_state = state.clone();
        next_state.mark_decision_claimed(
            decision.id(),
            lease.claim_number().as_non_zero(),
            sync_at,
        )?;
        lock.save_state(&next_state)?;
        *state = next_state;
        return Ok(ReconcileOutcome::ActiveLease {
            lease,
            synced_to_claimed: true,
        });
    }
    Ok(ReconcileOutcome::ActiveLease {
        lease,
        synced_to_claimed: false,
    })
}

fn reconcile_expired_lease(
    lock: &RunLock,
    state: &mut MachineState,
    claims: &ClaimStore,
    decision: &DecisionRecord,
    lease: ClaimLease,
    now: Timestamp,
    probe: &impl TraceProbe,
) -> Result<ReconcileOutcome, ClaimError> {
    let decision_id = decision.id();
    let sync_at = monotonic_claim_sync_time(decision, &lease, &now);
    let traces = probe.find_traces(decision, &lease)?;
    validate_traces(decision_id, &lease, &traces)?;

    if let Some(first_trace) = traces.first() {
        let summary = first_trace.summary_note()?;
        let record = HandledRecord::new(
            decision_id.clone(),
            now.clone(),
            Some(lease.claim_number().as_non_zero()),
            Some(summary.clone()),
        );
        let mut next_state = state.clone();
        next_state.mark_decision_handled(decision_id, now, record.claim_number(), Some(summary))?;
        lock.write_handled_record(&record)?;
        lock.save_state(&next_state)?;
        *state = next_state;
        let _ = claims.remove_matching_lease(&lease)?;
        return Ok(ReconcileOutcome::RecoveredHandledFromTraces {
            expired_lease: lease,
            traces,
            record,
        });
    }

    let next_claim_number = lease.claim_number().next()?;
    let reason = NonEmptyText::parse(format!(
        "lease #{} expired without action traces",
        lease.claim_number()
    ))
    .map_err(|_| ClaimError::InvalidField {
        field: "requeue_reason",
        reason: "generated requeue reason is not valid single-line text",
    })?;

    let mut next_state = state.clone();
    if decision.status() == DecisionStatus::Sent {
        next_state.mark_decision_claimed(
            decision_id,
            lease.claim_number().as_non_zero(),
            sync_at,
        )?;
    }
    next_state.requeue_decision_pending(decision_id, now, reason)?;
    lock.save_state(&next_state)?;
    *state = next_state;
    let _ = claims.remove_matching_lease(&lease)?;

    Ok(ReconcileOutcome::RequeuedPending {
        expired_lease: lease,
        next_claim_number,
    })
}

fn validate_lease_against_decision(
    decision: &DecisionRecord,
    lease: &ClaimLease,
) -> Result<(), ClaimError> {
    match decision.status() {
        DecisionStatus::Claimed => {
            if decision.last_claim_number() != Some(lease.claim_number().as_non_zero()) {
                return Err(ClaimError::LeaseIntegrityMismatch {
                    decision_id: decision.id().clone(),
                    reason: "claimed decision last_claim_number does not match lease file",
                });
            }
        }
        DecisionStatus::Sent => {
            if let Some(prev) = decision.last_claim_number()
                && lease.claim_number().as_non_zero() <= prev
            {
                return Err(ClaimError::LeaseIntegrityMismatch {
                    decision_id: decision.id().clone(),
                    reason: "lease claim_number must exceed previous recorded claim_number",
                });
            }
        }
        DecisionStatus::Pending | DecisionStatus::Handled | DecisionStatus::Obsolete => {}
    }
    Ok(())
}

fn monotonic_claim_sync_time(
    decision: &DecisionRecord,
    lease: &ClaimLease,
    now: &Timestamp,
) -> Timestamp {
    if lease.claimed_at() < decision.updated_at() {
        decision.updated_at().clone()
    } else if lease.claimed_at() > now {
        now.clone()
    } else {
        lease.claimed_at().clone()
    }
}

fn validate_traces(
    decision_id: &DecisionId,
    expired_lease: &ClaimLease,
    traces: &[ActionTrace],
) -> Result<(), ClaimError> {
    for trace in traces {
        if let Some(marker) = trace.marker() {
            if marker.decision_id() != decision_id {
                return Err(ClaimError::InvalidTrace {
                    decision_id: decision_id.clone(),
                    reason: "trace marker decision_id does not match decision",
                });
            }
            if marker.claim_number() > expired_lease.claim_number() {
                return Err(ClaimError::InvalidTrace {
                    decision_id: decision_id.clone(),
                    reason: "trace marker claim_number exceeds expired lease claim_number",
                });
            }
        }
    }
    Ok(())
}
