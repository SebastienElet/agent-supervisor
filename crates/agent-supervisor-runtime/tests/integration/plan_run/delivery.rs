use std::{cell::Cell, error::Error};

use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::{control, run::WakeupOutcome};

use crate::runtime_support::ts;

use super::{Dispatcher, Harness, Source};

#[test]
fn webhook_delivery_blocks_duplicates_without_reserving_compute() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let baseline = h.pass(0, &source, &dispatcher)?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    let sent = h.pass(2, &source, &dispatcher)?;
    assert_eq!(sent.sent_decisions.len(), 1);
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(state.planning().wakeups.len(), 1);
    let plan = h.pass(14, &source, &dispatcher)?.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert_eq!(dispatcher.calls.get(), 1);
    Ok(())
}

#[test]
fn uncertain_delivery_waits_for_ack_timeout_or_explicit_relaunch() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: None,
    };
    h.pass(0, &source, &dispatcher)?;
    assert!(h.pass(2, &source, &dispatcher).is_err());
    let held = h.store.load_state()?.ok_or("state")?;
    assert_eq!(held.planning().retry_after.len(), 1);
    let next = h.pass(14, &source, &dispatcher)?;
    assert_eq!(next.counters.wakeups, 0);
    assert_eq!(dispatcher.calls.get(), 1);
    let id = held.decisions().first().ok_or("pending")?.id();
    control::relaunch(&h.store, id, &ts("2026-12-15T14:15:00Z")?)?;
    let accepted = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    assert_eq!(h.pass(16, &source, &accepted)?.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn skipped_launch_releases_delivery_retry_guard() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let skipped = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Skipped),
    };
    h.pass(0, &source, &skipped)?;
    h.pass(2, &source, &skipped)?;
    let accepted = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    assert_eq!(h.pass(4, &source, &accepted)?.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn assignment_is_verified_again_immediately_before_dispatch() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source {
        unassign_at: Some(2),
        ..Source::new()
    };
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    let changed = h.pass(2, &source, &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 0);
    assert!(
        changed
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::NotAssigned)
    );
    let dropped = h.pass(4, &source, &dispatcher)?;
    assert!(dropped.pending_decisions.is_empty());
    assert!(!dropped.obsoleted_decisions.is_empty());
    Ok(())
}
