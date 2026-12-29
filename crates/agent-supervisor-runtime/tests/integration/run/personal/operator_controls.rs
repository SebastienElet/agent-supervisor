use std::error::Error;

use agent_supervisor_domain::AdapterId;
use agent_supervisor_runtime::{control, run::RunStatus};
use agent_supervisor_store::store::{DecisionStatus, RunMode};

use super::super::{
    RecordingDispatcher, StaticAdapter, StaticHerdr, StubCodexbar, TempRoot, adapter_result,
    comment, pr_open, run_pass, run_with_result, ts,
};

#[test]
fn pause_ignore_relaunch_and_observation_write_failure_preserve_delivery_guards()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "operator-controls")?;
    let store = tmp.store(RunMode::Live);
    control::set_paused(store.paths(), true)?;
    let report = run_pass(
        &store,
        ts("2026-12-15T14:00:00Z")?,
        &StaticHerdr::failing("must not collect"),
        &StaticAdapter::failing(AdapterId::Github, "must not collect"),
        &StubCodexbar::all_unavailable(),
        &RecordingDispatcher::failing_dispatch("must not dispatch"),
    )?;
    assert_eq!(report.status, RunStatus::Paused);
    assert!(!store.paths().state_file().exists());
    control::set_paused(store.paths(), false)?;
    let dispatcher = RecordingDispatcher::accepting();
    let pr = pr_open(42, 'a', "2026-12-15T14:02:00Z")?.build()?;
    let _ = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        adapter_result("2026-12-15T14:02:00Z", vec![pr], Vec::new(), Vec::new())?,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    let pr = pr_open(42, 'a', "2026-12-15T14:04:00Z")?
        .comment(comment("new", "alice", "2026-12-15T14:04:00Z")?)
        .build()?;
    let snapshot = adapter_result("2026-12-15T14:04:00Z", vec![pr], Vec::new(), Vec::new())?;
    let pending = run_with_result(
        &store,
        "2026-12-15T14:04:00Z",
        snapshot.clone(),
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    let id = pending.pending_decisions.first().ok_or("pending")?;
    control::ignore(&store, id)?;
    let ignored = run_with_result(
        &store,
        "2026-12-15T14:06:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(ignored.counters.wakeups, 0);
    assert_eq!(
        store
            .load_state()?
            .ok_or("state")?
            .historical_decision(id)
            .ok_or("ignored")?
            .status(),
        DecisionStatus::Obsolete
    );
    control::relaunch(&store, id, &ts("2026-12-15T14:07:00Z")?)?;
    let relaunched = run_with_result(
        &store,
        "2026-12-15T14:08:00Z",
        snapshot,
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(relaunched.counters.wakeups, 1);
    assert_eq!(dispatcher.batches().len(), 1);
    Ok(())
}
