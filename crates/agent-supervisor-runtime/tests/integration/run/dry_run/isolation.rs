use std::{error::Error, fs};

use agent_supervisor_domain::{CiConclusion, CommentThread, ExternalId, ThreadStatus};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, KIND_CI_FAILURE, KIND_PR_COMMENT, RunStatus,
};
use agent_supervisor_store::store::{DecisionStatus, RunMode};

use super::super::{
    RecordingDispatcher, StaticAdapter, StaticHerdr, StubCodexbar, TempRoot, adapter_result,
    ci_done, ci_running, comment, pr_open, run_pass, run_with_result, ts,
};

#[test]
fn dry_run_distinguishes_events_decisions_and_wakeups_and_writes_only_dry_run_state()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "dry-run-isolation")?;
    let dry_store = tmp.store(RunMode::DryRun);
    let live_store = tmp.store(RunMode::Live);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();

    let pr_t0 = pr_open(42, 'a', "2026-12-15T14:00:00Z")?
        .ci(ci_running("ci-main", "ci", 1, "2026-12-15T14:00:00Z")?)
        .build()?;
    let pass1 = run_with_result(
        &dry_store,
        "2026-12-15T14:00:00Z",
        adapter_result("2026-12-15T14:00:00Z", vec![pr_t0], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;

    assert_eq!(pass1.mode, RunMode::DryRun);
    assert_eq!(pass1.status, RunStatus::BaselineInitialized);
    assert_eq!(pass1.counters.events_detected, 0);
    assert_eq!(pass1.counters.decisions_needed, 0);
    assert_eq!(pass1.counters.wakeups, 0);
    assert!(dry_store.paths().database_file().exists());
    assert!(!live_store.paths().database_file().exists());

    let pr_t1 = pr_open(42, 'b', "2026-12-15T14:02:00Z")?
        .ci(ci_done(
            "ci-main",
            "ci",
            1,
            CiConclusion::Failure,
            "2026-12-15T14:02:00Z",
        )?)
        .ci(ci_done(
            "ci-docs",
            "docs",
            1,
            CiConclusion::Skipped,
            "2026-12-15T14:02:00Z",
        )?)
        .thread(CommentThread::new(
            ExternalId::parse("thread-1")?,
            ThreadStatus::Unresolved,
            false,
            vec![
                comment("c-1", "alice", "2026-12-15T14:01:00Z")?,
                comment("c-2", "bob", "2026-12-15T14:01:30Z")?,
            ],
        )?)
        .build()?;

    let pass2 = run_with_result(
        &dry_store,
        "2026-12-15T14:02:00Z",
        adapter_result("2026-12-15T14:02:00Z", vec![pr_t1], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;

    assert_eq!(pass2.status, RunStatus::Evaluated);
    assert_eq!(pass2.counters.events_detected, 5);
    assert_eq!(pass2.counters.decisions_created, 2);
    assert_eq!(pass2.counters.decisions_needed, 2);
    assert_eq!(pass2.counters.wakeups, 1);
    assert_eq!(pass2.sent_decisions.len(), 2);
    assert!(pass2.pending_decisions.is_empty());
    assert!(dispatcher.batches().is_empty());
    assert!(!live_store.paths().database_file().exists());
    assert!(!live_store.paths().lock_file().exists());

    let persisted = dry_store.load_state()?.ok_or("expected dry-run state")?;
    let kinds: Vec<&str> = persisted
        .decisions()
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(persisted.mode(), RunMode::DryRun);
    assert_eq!(kinds.len(), 2);
    assert!(kinds.contains(&KIND_CI_FAILURE));
    assert!(kinds.contains(&KIND_PR_COMMENT));
    for decision in persisted.decisions() {
        assert!(pass2.sent_decisions.contains(decision.id()));
        assert_eq!(decision.status(), DecisionStatus::Sent);
        let transition = decision
            .transitions()
            .last()
            .ok_or("expected sent transition")?;
        assert_eq!(transition.to(), DecisionStatus::Sent);
        assert_eq!(transition.at(), &ts("2026-12-15T14:02:00Z")?);
    }
    Ok(())
}

#[test]
fn dry_run_leaves_existing_live_state_untouched() -> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "dry-run-preserves-live")?;
    let live_store = tmp.store(RunMode::Live);
    let dry_store = tmp.store(RunMode::DryRun);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = DisabledWakeupDispatcher;

    let pr = pr_open(9, 'a', "2026-12-15T14:00:00Z")?.build()?;
    let snap = adapter_result("2026-12-15T14:00:00Z", vec![pr], Vec::new(), Vec::new())?;
    let _ = run_pass(
        &live_store,
        ts("2026-12-15T14:00:00Z")?,
        &herdr,
        &StaticAdapter::ok(snap.clone()),
        &codexbar,
        &dispatcher,
    )?;
    let live_bytes_before = fs::read(live_store.paths().database_file())?;

    let _ = run_pass(
        &dry_store,
        ts("2026-12-15T14:01:00Z")?,
        &herdr,
        &StaticAdapter::ok(snap),
        &codexbar,
        &dispatcher,
    )?;

    assert_eq!(
        fs::read(live_store.paths().database_file())?,
        live_bytes_before
    );
    assert!(dry_store.paths().database_file().exists());
    Ok(())
}
