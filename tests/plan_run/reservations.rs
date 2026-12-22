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

fn release(h: &Harness, work: &str, minute: u8) -> Result<std::process::Output, Box<dyn Error>> {
    Ok(
        std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["release-reservation", work, "--state-dir"])
            .arg(&h.root)
            .args(["--at", &format!("2026-12-15T14:{minute:02}:00Z")])
            .output()?,
    )
}

#[test]
fn explicitly_releasing_a_completed_reservation_allows_an_unchanged_issue_to_restart()
-> Result<(), Box<dyn Error>> {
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
    let state = h.store.load_state()?.ok_or("state")?;
    let work = state
        .planning()
        .reservations
        .keys()
        .next()
        .ok_or("reservation")?;
    let output = release(&h, work, 15)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .is_empty()
    );
    assert!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .executions
            .is_empty()
    );
    assert!(release(&h, work, 15)?.status.success());
    assert_eq!(h.pass(16, &source, &dispatcher)?.sent_decisions.len(), 1);
    assert_eq!(dispatcher.calls.get(), 2);
    Ok(())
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
fn release_refuses_active_starting_and_unverified_reservations_without_changing_state()
-> Result<(), Box<dyn Error>> {
    for mode in ["active", "starting", "unverified", "lease", "corrupt_lease"] {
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
        if mode == "corrupt_lease" {
            let id = reservation.candidate_id.clone();
            fs::create_dir_all(h.store.paths().state_dir().join("claims"))?;
            fs::write(
                h.store.paths().state_dir().join("claims").join(id),
                b"corrupt",
            )?;
        }
        if mode == "lease" {
            use agent_supervisor::claims::{
                ClaimAcquisition, ClaimStore, ExecutionId, ManualClock,
            };
            let id = agent_supervisor::store::DecisionId::parse(&reservation.candidate_id)?;
            let decision = state.find_decision(&id).ok_or("decision")?;
            assert!(matches!(
                ClaimStore::from_store(&h.store).try_acquire_for_decision(
                    decision,
                    &ExecutionId::parse("release-test")?,
                    &ManualClock::new(Timestamp::parse("2026-12-15T14:03:00Z")?),
                )?,
                ClaimAcquisition::Acquired(_)
            ));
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
        let before = fs::read(h.store.paths().state_file())?;
        assert!(!release(&h, &work, 15)?.status.success(), "{mode}");
        assert_eq!(fs::read(h.store.paths().state_file())?, before, "{mode}");
    }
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

#[test]
fn releasing_a_dry_run_reservation_leaves_live_state_untouched() -> Result<(), Box<dyn Error>> {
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
    let live = fs::read(h.store.paths().state_file())?;
    let dry_store = StateStore::new(&h.root, RunMode::DryRun);
    let mut value: Value = serde_json::from_slice(&live)?;
    *value.get_mut("mode").ok_or("mode")? = json!("dry_run");
    let RunLockAcquisition::Acquired(lock) = dry_store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    lock.save_state(&serde_json::from_value(value)?)?;
    lock.release()?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["release-reservation", &work, "--dry-run", "--state-dir"])
        .arg(&h.root)
        .args(["--at", "2026-12-15T14:15:00Z"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        dry_store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .is_empty()
    );
    assert_eq!(fs::read(h.store.paths().state_file())?, live);
    Ok(())
}

#[test]
fn release_respects_the_pass_lock_and_clock() -> Result<(), Box<dyn Error>> {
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
    let before = fs::read(h.store.paths().state_file())?;
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    assert!(!release(&h, &work, 15)?.status.success());
    lock.release()?;
    assert!(!release(&h, &work, 1)?.status.success());
    assert_eq!(fs::read(h.store.paths().state_file())?, before);
    Ok(())
}
