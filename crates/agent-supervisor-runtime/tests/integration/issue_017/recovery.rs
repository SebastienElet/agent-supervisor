use std::{collections::BTreeSet, error::Error, fs, path::PathBuf};

use agent_supervisor_domain::AdapterId;
use agent_supervisor_runtime::run::{DisabledWakeupDispatcher, RunReport, RunStatus};
use agent_supervisor_store::store::{
    DecisionRecord, DecisionStatus, MachineState, RunLockAcquisition, RunMode, StateStore,
};

use crate::runtime_support::{adapter::RecordingDispatcher, temp_root::TempRoot};

use super::{
    BEFORE, INITIAL_AT, INTERRUPTED, INTERRUPTED_AT, PENDING_AT, RESTART_AT, RESTARTED,
    helper::Helper, pass, snapshot,
};

#[test]
fn killed_staged_write_preserves_previous_state_and_replays_all_events()
-> Result<(), Box<dyn Error>> {
    assert_recovery("staged")
}

#[test]
fn killed_partial_write_is_discarded_without_losing_events() -> Result<(), Box<dyn Error>> {
    assert_recovery("truncated")
}

#[test]
fn killed_run_after_commit_keeps_pending_decisions_without_duplicates() -> Result<(), Box<dyn Error>>
{
    assert_recovery("committed")
}

fn reserve_committed_reference(phase: &str, reference: &StateStore) -> Result<(), Box<dyn Error>> {
    if phase == "committed" {
        let disconnected = RecordingDispatcher::failing_dispatch("connection lost");
        assert!(pass(reference, INTERRUPTED_AT, INTERRUPTED, &disconnected).is_err());
        assert_eq!(
            reference
                .load_state()?
                .ok_or("state")?
                .planning()
                .retry_after
                .len(),
            INTERRUPTED.len()
        );
    }
    Ok(())
}

fn expected_events(ids: &[&str]) -> BTreeSet<String> {
    ids.iter()
        .map(|id| format!("github:acme/service#17:comment={id}"))
        .collect()
}

fn assert_replayed_events(
    store: &StateStore,
    initial: &MachineState,
    report: &RunReport,
    new_ids: &[&str],
) -> Result<MachineState, Box<dyn Error>> {
    assert_eq!(report.status, RunStatus::Evaluated);
    assert_eq!(
        report
            .new_events
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>(),
        expected_events(new_ids)
    );
    assert_eq!(report.counters.events_detected, new_ids.len());
    assert_eq!(report.counters.decisions_created, new_ids.len());
    assert_eq!(report.pending_decisions.len(), RESTARTED.len());
    let recovered = store.load_state()?.ok_or("missing recovered state")?;
    assert_eq!(
        recovered
            .adapter_memory(AdapterId::Github)
            .ok_or("memory")?
            .events
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>(),
        snapshot(RESTART_AT, RESTARTED)?
            .event_ids()
            .into_iter()
            .collect::<BTreeSet<_>>()
    );
    assert_eq!(recovered.decisions().len(), RESTARTED.len());
    assert!(recovered.history().is_empty());
    assert!(
        recovered
            .decisions()
            .iter()
            .all(|decision| decision.status() == DecisionStatus::Pending)
    );
    assert_eq!(
        recovered
            .decisions()
            .iter()
            .flat_map(DecisionRecord::event_ids)
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>(),
        expected_events(RESTARTED)
    );
    for prior in initial.decisions() {
        assert_eq!(recovered.active_decision(prior.id()), Some(prior));
    }
    Ok(recovered)
}

fn assert_recovery(phase: &str) -> Result<(), Box<dyn Error>> {
    let temp = TempRoot::new("issue-017", "recovery")?;
    let store = StateStore::new(temp.join("interrupted"), RunMode::Live);
    let reference = StateStore::new(temp.join("reference"), RunMode::Live);
    for target in [&store, &reference] {
        let baseline = pass(target, INITIAL_AT, &[], &DisabledWakeupDispatcher)?;
        assert_eq!(baseline.status, RunStatus::BaselineInitialized);
        let prior = pass(target, PENDING_AT, BEFORE, &DisabledWakeupDispatcher)?;
        assert_eq!(prior.counters.decisions_created, 1);
    }
    let initial = store.load_state()?.ok_or("missing initial state")?;
    let candidate_report = pass(
        &reference,
        INTERRUPTED_AT,
        INTERRUPTED,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(candidate_report.counters.events_detected, 2);
    assert_eq!(candidate_report.counters.decisions_created, 2);
    reserve_committed_reference(phase, &reference)?;
    let candidate = reference.load_state()?.ok_or("missing candidate state")?;
    fs::write(
        store.paths().root().join("candidate.json"),
        serde_json::to_vec(&candidate)?,
    )?;

    let mut interrupted = Helper::spawn(store.paths().root(), phase)?;
    let stale_temp_path = if phase == "committed" {
        None
    } else {
        let message = interrupted.message()?;
        let path = PathBuf::from(
            message
                .strip_prefix("TEMP:")
                .ok_or("missing temporary path")?,
        );
        assert_eq!(path.parent(), Some(store.paths().state_dir()));
        if phase == "truncated" {
            Some(path)
        } else {
            assert_eq!(path, store.paths().database_file());
            None
        }
    };
    assert_eq!(interrupted.message()?, "READY");
    assert!(matches!(
        store.try_acquire_run_lock()?,
        RunLockAcquisition::Busy
    ));
    let lock_metadata = fs::read(store.paths().lock_file())?;
    assert_eq!(
        String::from_utf8(lock_metadata.clone())?,
        format!("pid={}\n", interrupted.child.id())
    );
    let expected_state = if phase == "committed" {
        &candidate
    } else {
        &initial
    };
    assert_eq!(store.load_state()?.as_ref(), Some(expected_state));
    interrupted.child.kill()?;
    assert!(!interrupted.wait()?.success());
    assert_eq!(store.load_state()?.as_ref(), Some(expected_state));
    assert_eq!(fs::read(store.paths().lock_file())?, lock_metadata);
    if let Some(path) = &stale_temp_path {
        assert!(path.exists());
    }

    let mut restarted = Helper::spawn(store.paths().root(), "restart")?;
    let report = restarted.report()?;
    let new_ids: &[&str] = if phase == "committed" {
        &["IC_downtime"]
    } else {
        &["IC_new_1", "IC_new_2", "IC_downtime"]
    };
    let recovered = assert_replayed_events(&store, &initial, &report, new_ids)?;
    if let Some(path) = stale_temp_path {
        assert!(!path.exists());
    }
    assert_eq!(
        fs::read_to_string(store.paths().lock_file())?,
        format!("pid={}\n", restarted.child.id())
    );

    let mut repeated = Helper::spawn(store.paths().root(), "restart")?;
    let replay = repeated.report()?;
    assert_eq!(replay.status, RunStatus::Evaluated);
    assert_eq!(replay.counters.events_detected, 0);
    assert_eq!(replay.counters.decisions_created, 0);
    assert_eq!(replay.pending_decisions, report.pending_decisions);
    assert_eq!(store.load_state()?, Some(recovered));
    Ok(())
}
