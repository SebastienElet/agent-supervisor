use super::*;

#[test]
fn decision_lifecycle_rejects_invalid_transitions_regressions_and_duplicates()
-> Result<(), Box<dyn Error>> {
    assert!(matches!(
        DecisionRecord::new_pending(
            DecisionId::parse("empty-events")?,
            DecisionKind::parse("handle_pr")?,
            Vec::new(),
            text("No events")?,
            ts("2026-12-15T14:00:00Z")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));
    let ev = sample_event("IC_DUP")?;
    assert!(matches!(
        DecisionRecord::new_pending(
            DecisionId::parse("dup-events")?,
            DecisionKind::parse("handle_pr")?,
            vec![ev.clone(), ev],
            text("Duplicate events")?,
            ts("2026-12-15T14:00:00Z")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));

    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    let d1 = DecisionId::parse("dec-1")?;
    state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:00:00Z")?)?;

    assert!(matches!(
        state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:01:00Z")?),
        Err(StoreError::DuplicateDecision { .. })
    ));
    assert!(matches!(
        state.mark_decision_claimed(&d1, nz(1)?, ts("2026-12-15T14:01:00Z")?),
        Err(StoreError::InvalidTransition {
            from: "pending",
            to: "claimed"
        })
    ));
    assert!(matches!(
        state.mark_decision_handled(&d1, ts("2026-12-15T14:01:00Z")?, None, None),
        Err(StoreError::InvalidTransition {
            from: "pending",
            to: "handled"
        })
    ));
    assert!(matches!(
        state.mark_decision_sent(&d1, ts("2026-12-15T13:59:59Z")?),
        Err(StoreError::InvalidCombination { .. })
    ));

    state.mark_decision_sent(&d1, ts("2026-12-15T14:01:00Z")?)?;
    state.mark_decision_claimed(&d1, nz(2)?, ts("2026-12-15T14:02:00Z")?)?;
    assert!(matches!(
        state.mark_decision_handled(&d1, ts("2026-12-15T14:03:00Z")?, Some(nz(1)?), None),
        Err(StoreError::ClaimNumberNotIncreasing {
            previous: 2,
            attempted: 1
        })
    ));

    state.requeue_decision_pending(&d1, ts("2026-12-15T14:23:00Z")?, text("Lease expired")?)?;
    state.mark_decision_sent(&d1, ts("2026-12-15T14:24:00Z")?)?;
    assert!(matches!(
        state.mark_decision_claimed(&d1, nz(2)?, ts("2026-12-15T14:25:00Z")?),
        Err(StoreError::ClaimNumberNotIncreasing {
            previous: 2,
            attempted: 2
        })
    ));
    assert!(matches!(
        state.mark_decision_claimed(&d1, nz(1)?, ts("2026-12-15T14:25:00Z")?),
        Err(StoreError::ClaimNumberNotIncreasing {
            previous: 2,
            attempted: 1
        })
    ));

    state.mark_decision_obsolete(
        &d1,
        ts("2026-12-15T14:26:00Z")?,
        text("PR closed manually")?,
    )?;
    assert!(matches!(
        state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:27:00Z")?),
        Err(StoreError::DuplicateDecision { .. })
    ));
    assert!(matches!(
        state.mark_decision_sent(&d1, ts("2026-12-15T14:27:00Z")?),
        Err(StoreError::DecisionNotFound { .. })
    ));

    let mut terminal = state
        .historical_decision(&d1)
        .ok_or("expected dec-1 in history")?
        .clone();
    assert!(matches!(
        terminal.mark_sent(ts("2026-12-15T14:27:00Z")?),
        Err(StoreError::InvalidTransition {
            from: "obsolete",
            to: "sent"
        })
    ));

    Ok(())
}
