use super::*;
use agent_supervisor_runtime::webhook::{DecisionRetryPolicy, reconcile_decisions};
use std::num::NonZeroU32;

#[test]
fn pending_acknowledgements_and_lowered_limits_are_reconciled_without_redelivery()
-> Result<(), Box<dyn Error>> {
    for handled in [true, false] {
        let tmp = TempDir::new("pending-recovery")?;
        let store = StateStore::new(tmp.path(), RunMode::Live);
        let at = ts("2026-12-15T14:00:00Z")?;
        let mut state =
            agent_supervisor_store::store::MachineState::empty(RunMode::Live, at.clone());
        let id = DecisionId::parse("pending-retry")?;
        state.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse("declared_blocked")?,
            vec!["github:owner/project#1:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?],
            NonEmptyText::parse("Human input")?,
            at.clone(),
        )?)?;
        state.mark_decision_sent(&id, at.clone())?;
        state.requeue_decision_pending(&id, at.clone(), NonEmptyText::parse("Retry")?)?;
        if handled {
            write_handled(
                &store,
                &HandledRecord::new(id.clone(), at.clone(), None, None),
            )?;
            assert_eq!(store.paths().handled_path(&id).extension(), None);
        }
        let policy = DecisionRetryPolicy {
            max_attempts: NonZeroU32::MIN,
            ..DecisionRetryPolicy::default()
        };
        reconcile_decisions(&mut state, store.paths(), &at, policy)?;
        assert_eq!(
            state.find_decision(&id).map(DecisionRecord::status),
            Some(if handled {
                DecisionStatus::Handled
            } else {
                DecisionStatus::AwaitingHuman
            })
        );
        lifecycle::save(&store, &state)?;
        assert_eq!(store.load_state()?.ok_or("state")?, state);
    }
    Ok(())
}

fn write_handled(store: &StateStore, record: &HandledRecord) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.write_handled_record(record)?;
    lock.release()?;
    Ok(())
}

pub fn exhaust(
    state: &mut agent_supervisor_store::store::MachineState,
    store: &StateStore,
    at: &Timestamp,
) -> Result<(), Box<dyn Error>> {
    reconcile_decisions(
        state,
        store.paths(),
        at,
        DecisionRetryPolicy {
            max_attempts: NonZeroU32::MIN,
            ..DecisionRetryPolicy::default()
        },
    )?;
    Ok(())
}

#[test]
fn exhausted_decisions_can_still_be_claimed_and_completed() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_store::claims::{
        ActionTrace, ClaimAcquisition, ClaimError, ClaimLease, TraceProbe, reconcile_decision,
    };
    struct NoTraces;
    impl TraceProbe for NoTraces {
        fn find_traces(
            &self,
            _decision: &DecisionRecord,
            _lease: &ClaimLease,
        ) -> Result<Vec<ActionTrace>, ClaimError> {
            Ok(Vec::new())
        }
    }
    let tmp = TempDir::new("late-human-claim")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = ts("2026-12-15T14:00:00Z")?;
    let clock = ManualClock::new(at.clone());
    let mut state = agent_supervisor_store::store::MachineState::empty(RunMode::Live, at.clone());
    let id = DecisionId::parse("human-claim")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("declared_blocked")?,
        vec!["github:owner/project#1:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?],
        NonEmptyText::parse("Human input required")?,
        at.clone(),
    )?)?;
    state.mark_decision_sent(&id, at.clone())?;
    exhaust(&mut state, &store, &at)?;
    let claims = ClaimStore::new(store.paths().clone());
    let ClaimAcquisition::Acquired(lease) = claims.try_acquire_for_decision(
        state.active_decision(&id).ok_or("decision")?,
        &ExecutionId::parse("late-human")?,
        &clock,
    )?
    else {
        return Err("claim not acquired".into());
    };
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    reconcile_decision(&lock, &mut state, &id, &clock, &NoTraces)?;
    assert_eq!(
        state.active_decision(&id).map(DecisionRecord::status),
        Some(DecisionStatus::Claimed)
    );
    lock.write_handled_record(&HandledRecord::new(
        id.clone(),
        at,
        Some(lease.claim_number().as_non_zero()),
        None,
    ))?;
    reconcile_decision(&lock, &mut state, &id, &clock, &NoTraces)?;
    assert_eq!(
        state.historical_decision(&id).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert!(claims.read_lease(&id)?.is_none());
    lock.release()?;
    Ok(())
}
