use super::*;
use agent_supervisor_runtime::webhook::{DecisionRetryPolicy, reconcile_decisions};
use std::num::NonZeroU32;

#[test]
fn lowered_limits_are_reconciled_to_awaiting_human_without_redelivery() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("pending-recovery")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = ts("2026-12-15T14:00:00Z")?;
    let mut state = agent_supervisor_store::store::MachineState::empty(RunMode::Live, at.clone());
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
    let policy = DecisionRetryPolicy {
        max_attempts: NonZeroU32::MIN,
        ..DecisionRetryPolicy::default()
    };
    reconcile_decisions(&mut state, store.paths(), &at, policy)?;
    assert_eq!(
        state.find_decision(&id).map(DecisionRecord::status),
        Some(DecisionStatus::AwaitingHuman)
    );
    lifecycle::save(&store, &state)?;
    assert_eq!(store.load_state()?.ok_or("state")?, state);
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
