use std::{error::Error, fs};

use agent_supervisor_collect::github::DigestError;
use agent_supervisor_process::route::{Agent, CandidateStatus};
use agent_supervisor_runtime::run::{DisabledWakeupDispatcher, RunError, RunStatus};
use agent_supervisor_store::store::DecisionStatus;

use crate::runtime_support::adapter::RecordingDispatcher;

use super::{Scenario, assert_delivered_once};

#[test]
fn three_gh_and_codexbar_outages_preserve_state_and_recover_all_events()
-> Result<(), Box<dyn Error>> {
    let scenario = Scenario::new()?;
    let dispatcher = RecordingDispatcher::accepting();
    let baseline = scenario.pass(0, &dispatcher)?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert!(baseline.new_events.is_empty());
    let mut expected = vec![scenario.add_comment("before-outage", 1)?];
    let seeded = scenario.pass(2, &DisabledWakeupDispatcher)?;
    assert_eq!(seeded.new_events, expected);
    assert_eq!(seeded.pending_decisions.len(), 1);
    let state_before = scenario.store.load_state()?.ok_or("state")?;
    let blocked_before = agent_supervisor_runtime::run::read_blocked_state(scenario.store.paths())?;
    fs::write(scenario.root.join("gh-down"), [])?;
    fs::write(scenario.root.join("codexbar-down"), [])?;

    for minute in [4, 6, 8] {
        expected.push(scenario.add_comment(&format!("during-outage-{minute}"), minute - 1)?);
        assert!(matches!(
            scenario.pass(minute, &dispatcher),
            Err(RunError::Digest(DigestError::CommandFailed {
                exit_code: Some(1),
                stderr,
            })) if stderr == "network unreachable"
        ));
        assert_eq!(scenario.store.load_state()?.as_ref(), Some(&state_before));
        assert_eq!(
            agent_supervisor_runtime::run::read_blocked_state(scenario.store.paths())?,
            blocked_before
        );
        assert!(dispatcher.batches().is_empty());
    }

    fs::remove_file(scenario.root.join("gh-down"))?;
    fs::remove_file(scenario.root.join("codexbar-down"))?;
    let recovered = scenario.pass(10, &dispatcher)?;
    assert_eq!(recovered.status, RunStatus::Evaluated);
    assert_eq!(
        recovered.new_events,
        expected.get(1..).ok_or("expected outage events")?
    );
    assert_eq!(recovered.counters.events_detected, 3);
    assert_eq!(recovered.counters.decisions_created, 3);
    assert_eq!(recovered.counters.wakeups, 1);
    assert!(recovered.pending_decisions.is_empty());
    assert!(recovered.obsoleted_decisions.is_empty());
    assert_eq!(recovered.sent_decisions.len(), 4);
    assert!(
        seeded
            .pending_decisions
            .iter()
            .all(|id| recovered.sent_decisions.contains(id))
    );
    let repeated = scenario.pass(12, &dispatcher)?;
    assert!(repeated.new_events.is_empty());
    assert_eq!(repeated.counters.decisions_created, 0);
    assert_eq!(repeated.counters.wakeups, 0);
    assert_delivered_once(&scenario, &dispatcher, &expected)
}

#[test]
fn three_codexbar_outages_keep_collecting_events_and_defer_delivery_until_recovery()
-> Result<(), Box<dyn Error>> {
    let scenario = Scenario::new()?;
    let dispatcher = RecordingDispatcher::accepting();
    let baseline = scenario.pass(0, &dispatcher)?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    fs::write(scenario.root.join("codexbar-down"), [])?;
    let mut expected = Vec::new();
    let mut pending = Vec::new();

    for minute in [2, 4, 6] {
        let event = scenario.add_comment(&format!("quota-outage-{minute}"), minute - 1)?;
        let report = scenario.pass(minute, &dispatcher)?;
        assert_eq!(report.new_events, vec![event.clone()]);
        expected.push(event);
        pending.extend(report.created_decisions);
        assert_eq!(report.counters.events_detected, 1);
        assert_eq!(report.counters.decisions_created, 1);
        assert_eq!(report.counters.wakeups, 0);
        assert_eq!(report.pending_decisions, pending);
        assert!(report.obsoleted_decisions.is_empty());
        let route = report.route.ok_or("expected quota result")?;
        assert_eq!(route.agent, Agent::None);
        assert_eq!(route.evaluations.len(), 3);
        assert!(
            route
                .evaluations
                .iter()
                .all(|candidate| candidate.status == CandidateStatus::Unavailable)
        );
        assert!(dispatcher.batches().is_empty());
        let stored = scenario
            .store
            .load_state()?
            .ok_or("expected pending state")?;
        assert_eq!(stored.decisions().len(), expected.len());
        assert!(
            stored
                .decisions()
                .iter()
                .all(|decision| decision.status() == DecisionStatus::Pending)
        );
        assert!(stored.history().is_empty());
    }

    fs::remove_file(scenario.root.join("codexbar-down"))?;
    let recovered = scenario.pass(8, &dispatcher)?;
    assert_eq!(recovered.status, RunStatus::Evaluated);
    assert!(recovered.new_events.is_empty());
    assert_eq!(recovered.counters.decisions_created, 0);
    assert_eq!(recovered.counters.wakeups, 1);
    assert_eq!(recovered.sent_decisions, pending);
    assert!(recovered.pending_decisions.is_empty());
    let repeated = scenario.pass(10, &dispatcher)?;
    assert!(repeated.new_events.is_empty());
    assert_eq!(repeated.counters.decisions_created, 0);
    assert_eq!(repeated.counters.wakeups, 0);
    assert_delivered_once(&scenario, &dispatcher, &expected)
}
