use std::error::Error;

use agent_supervisor_runtime::run::{RunPolicies, run_pass_with_sources};
use agent_supervisor_store::store::{DecisionStatus, RunLockAcquisition, RunMode};

use crate::scheduling;

use super::{
    super::{
        RecordingDispatcher, StaticAdapter, StaticHerdr, TempRoot, adapter_result, ticket, ts,
    },
    codex_with_cursor_extra_window, linear_run_result, linear_ticket,
};

#[test]
fn multiple_sources_observe_work_and_dispatch_only_personal_decisions() -> Result<(), Box<dyn Error>>
{
    let tmp = TempRoot::new("run", "combined-dispatch")?;
    let store = tmp.store(RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = codex_with_cursor_extra_window();
    let dispatcher = RecordingDispatcher::accepting();
    let policies = RunPolicies {
        planning: scheduling::policy(),
        ..RunPolicies::default()
    };
    let at = "2026-12-15T14:00:00Z";
    let github = StaticAdapter::ok(adapter_result(at, Vec::new(), Vec::new(), Vec::new())?);
    let linear = StaticAdapter::ok(linear_run_result(at, Vec::new())?);
    let _ = run_pass_with_sources(
        &store,
        ts(at)?,
        &herdr,
        &[&github, &linear],
        &codexbar,
        &dispatcher,
        &policies,
    )?;
    let at = "2026-12-15T14:02:00Z";
    let github = StaticAdapter::ok(adapter_result(
        at,
        Vec::new(),
        vec![ticket("99", "open", at)?],
        Vec::new(),
    )?);
    let linear = StaticAdapter::ok(linear_run_result(
        at,
        vec![linear_ticket(
            "linear-42",
            "ENG-42",
            "Handle work",
            "started",
            at,
            Vec::new(),
            Vec::new(),
        )?],
    )?);
    let report = run_pass_with_sources(
        &store,
        ts(at)?,
        &herdr,
        &[&github, &linear],
        &codexbar,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.counters.events_detected, 2);
    assert_eq!(report.counters.wakeups, 1);
    let batches = dispatcher.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches.first().ok_or("batch")?.decisions.len(), 1);
    let at = "2026-12-15T14:04:00Z";
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let state = lock.load_state()?.ok_or("state")?;
    let linear_decision = state
        .decisions()
        .iter()
        .find(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| event.to_string().starts_with("linear:"))
        })
        .ok_or("Linear decision")?
        .id()
        .clone();
    assert_eq!(
        state
            .active_decision(&linear_decision)
            .ok_or("Linear observation")?
            .status(),
        DecisionStatus::Pending
    );
    lock.save_state(&state)?;
    lock.release()?;
    let report = run_pass_with_sources(
        &store,
        ts(at)?,
        &herdr,
        &[&github],
        &codexbar,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.counters.decisions_deferred, 1);
    assert!(report.obsoleted_decisions.is_empty());
    assert_eq!(report.counters.events_detected, 0);
    assert_eq!(report.counters.wakeups, 0);
    assert_eq!(dispatcher.batches().len(), 1);
    Ok(())
}
