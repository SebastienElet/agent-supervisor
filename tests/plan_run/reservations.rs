use super::*;

#[test]
fn malformed_persisted_reservations_fail_closed() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    h.pass(2, &source, &dispatcher)?;
    let state = h.store.load_state()?.ok_or("state")?;
    let mut invalid = serde_json::to_value(&state)?;
    let work = state
        .planning()
        .reservations
        .keys()
        .next()
        .ok_or("reservation")?;
    *invalid
        .get_mut("planning")
        .and_then(|planning| planning.get_mut("reservations"))
        .and_then(|reservations| reservations.get_mut(work))
        .and_then(|reservation| reservation.get_mut("work_id"))
        .ok_or("reservation")? = json!("another/repository#2");
    assert!(serde_json::from_value::<agent_supervisor::store::MachineState>(invalid).is_err());
    Ok(())
}

fn record_execution(h: &Harness) -> Result<String, Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    let reservation = state
        .planning()
        .reservations
        .values()
        .next()
        .ok_or("reservation")?
        .clone();
    let decision = state
        .find_decision(&agent_supervisor::store::DecisionId::parse(
            &reservation.candidate_id,
        )?)
        .ok_or("decision")?
        .clone();
    state.planning_mut().executions.insert(
        reservation.work_id.clone(),
        agent_supervisor::run::dispatch::Execution {
            decision_id: reservation.candidate_id,
            workflow: "ticket".into(),
            step: "start".into(),
            terminal_id: "term-1".into(),
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
        },
    );
    state.insert_pending_decision(agent_supervisor::store::DecisionRecord::new_pending(
        agent_supervisor::store::DecisionId::parse("finish-alert")?,
        agent_supervisor::store::DecisionKind::parse("finished_without_pr")?,
        decision.event_ids().to_vec(),
        agent_supervisor::state::NonEmptyText::parse("Missing PR")?,
        state.updated_at().clone(),
    )?)?;
    lock.save_state(&state)?;
    Ok(reservation.work_id)
}

#[test]
fn an_updated_issue_retires_its_completed_reservation_and_can_restart() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    h.pass(2, &source, &dispatcher)?;
    record_execution(&h)?;
    let unchanged = h
        .pass(
            14,
            &source,
            &agent_supervisor::run::DisabledWakeupDispatcher,
        )?
        .plan
        .ok_or("plan")?;
    assert!(
        unchanged
            .items
            .iter()
            .any(|item| item.reason == Reason::Reserved)
    );
    assert_eq!(dispatcher.calls.get(), 1);
    source.edit("updatedAt", json!("2026-12-15T14:15:00Z"))?;
    let restarted = h.pass(16, &source, &dispatcher)?;
    assert_eq!(restarted.sent_decisions.len(), 1);
    assert_eq!(dispatcher.calls.get(), 2);
    assert!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .executions
            .is_empty()
    );
    h.pass(28, &source, &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 2);
    Ok(())
}

#[test]
fn an_equal_timestamp_does_not_remove_the_anti_loop_guard() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    h.pass(2, &source, &dispatcher)?;
    source.edit("updatedAt", json!("2026-12-15T14:02:00Z"))?;
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state
        .planning_mut()
        .reservations
        .values_mut()
        .next()
        .ok_or("reservation")?
        .reserved_at = Timestamp::parse("2026-12-15T14:02:00.000Z")?;
    lock.save_state(&state)?;
    lock.release()?;
    let plan = h.pass(14, &source, &dispatcher)?.plan.ok_or("plan")?;
    assert!(
        plan.items
            .iter()
            .any(|item| item.reason == Reason::Reserved)
    );
    assert_eq!(dispatcher.calls.get(), 1);
    Ok(())
}

#[test]
fn issue_updates_preserve_active_and_uncertain_reservations() -> Result<(), Box<dyn Error>> {
    for mode in ["active", "starting", "unverified"] {
        let h = Harness::new()?;
        let source = Source::new();
        let dispatcher = Dispatcher {
            store: &h.store,
            calls: Cell::new(0),
            outcome: Some(WakeupOutcome::Sent),
        };
        h.pass(0, &source, &dispatcher)?;
        h.pass(2, &source, &dispatcher)?;
        let work = record_execution(&h)?;
        let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
            return Err("lock".into());
        };
        let mut state = lock.load_state()?.ok_or("state")?;
        let reservation = state
            .planning_mut()
            .reservations
            .get_mut(&work)
            .ok_or("reservation")?;
        if mode == "active" {
            reservation.active = true;
        }
        if mode == "starting" {
            reservation.delivery = ReservationDelivery::Starting;
        }
        if mode == "unverified" {
            state
                .planning_mut()
                .executions
                .get_mut(&work)
                .ok_or("execution")?
                .verified = false;
        }
        lock.save_state(&state)?;
        lock.release()?;
        source.edit("updatedAt", json!("2026-12-15T14:15:00Z"))?;
        h.pass(
            16,
            &source,
            &agent_supervisor::run::DisabledWakeupDispatcher,
        )?;
        assert!(
            h.store
                .load_state()?
                .ok_or("state")?
                .planning()
                .reservations
                .contains_key(&work),
            "{mode}"
        );
        assert_eq!(dispatcher.calls.get(), 1);
    }
    Ok(())
}
