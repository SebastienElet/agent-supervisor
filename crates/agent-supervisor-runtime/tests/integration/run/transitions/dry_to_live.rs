use std::error::Error;

use agent_supervisor_domain::{AdapterId, AdapterResult, CiConclusion, EventId, PullRequest};
use agent_supervisor_runtime::run::RunStatus;
use agent_supervisor_store::store::RunMode;

use super::super::{
    RecordingDispatcher, StaticAdapter, StaticHerdr, StubCodexbar, TempRoot, adapter_result,
    ci_done, ci_running, comment, pr_open, run_pass, ts,
};

fn pr10_after_ci_pass(
    updated_at: &str,
    extra_comment: Option<(&str, &str, &str)>,
) -> Result<PullRequest, Box<dyn Error>> {
    let mut builder = pr_open(10, 'a', updated_at)?
        .ci(ci_done(
            "ci-1",
            "ci",
            1,
            CiConclusion::Failure,
            "2026-12-15T14:02:00Z",
        )?)
        .ci(ci_done(
            "ci-1",
            "ci",
            2,
            CiConclusion::Success,
            "2026-12-15T14:03:30Z",
        )?)
        .comment(comment("c-sim-1", "alice", "2026-12-15T14:01:30Z")?);
    if let Some((id, author, at)) = extra_comment {
        builder = builder.comment(comment(id, author, at)?);
    }
    builder.build()
}

fn switch_scenario_snapshots() -> Result<[AdapterResult; 4], Box<dyn Error>> {
    let s0 = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![
            pr_open(10, 'a', "2026-12-15T14:00:00Z")?
                .ci(ci_running("ci-1", "ci", 1, "2026-12-15T14:00:00Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s1 = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            pr_open(10, 'a', "2026-12-15T14:02:00Z")?
                .ci(ci_done(
                    "ci-1",
                    "ci",
                    1,
                    CiConclusion::Failure,
                    "2026-12-15T14:02:00Z",
                )?)
                .comment(comment("c-sim-1", "alice", "2026-12-15T14:01:30Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s2 = adapter_result(
        "2026-12-15T14:04:00Z",
        vec![pr10_after_ci_pass("2026-12-15T14:04:00Z", None)?],
        Vec::new(),
        Vec::new(),
    )?;
    let s3 = adapter_result(
        "2026-12-15T14:06:00Z",
        vec![pr10_after_ci_pass(
            "2026-12-15T14:06:00Z",
            Some(("c-real-2", "bob", "2026-12-15T14:05:30Z")),
        )?],
        Vec::new(),
        Vec::new(),
    )?;
    Ok([s0, s1, s2, s3])
}

#[test]
fn dry_run_then_switch_to_live_starts_from_current_snapshot_with_zero_simulated_decisions()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "dry-run-then-switch")?;
    let dry_store = tmp.store(RunMode::DryRun);
    let live_store = tmp.store(RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dry_dispatcher = RecordingDispatcher::accepting();
    let live_dispatcher = RecordingDispatcher::accepting();
    let [s0, s1, s2, s3] = switch_scenario_snapshots()?;

    let _ = run_pass(
        &dry_store,
        ts("2026-12-15T14:00:00Z")?,
        &herdr,
        &StaticAdapter::ok(s0),
        &codexbar,
        &dry_dispatcher,
    )?;
    let dry_pass2 = run_pass(
        &dry_store,
        ts("2026-12-15T14:02:00Z")?,
        &herdr,
        &StaticAdapter::ok(s1),
        &StubCodexbar::all_unavailable(),
        &dry_dispatcher,
    )?;
    assert_eq!(dry_pass2.counters.decisions_created, 2);
    let dry_pass3 = run_pass(
        &dry_store,
        ts("2026-12-15T14:04:00Z")?,
        &herdr,
        &StaticAdapter::ok(s2.clone()),
        &codexbar,
        &dry_dispatcher,
    )?;
    assert_eq!(dry_pass3.counters.decisions_obsoleted, 1);
    assert_eq!(dry_pass3.counters.decisions_needed, 2);
    assert_eq!(dry_pass3.counters.wakeups, 1);
    assert_eq!(dry_pass3.sent_decisions.len(), 2);
    assert!(dry_dispatcher.batches().is_empty());
    assert!(!live_store.paths().state_file().exists());
    let dry_before_switch = dry_store.load_state()?.ok_or("expected dry-run state")?;

    let live_pass1 = run_pass(
        &live_store,
        ts("2026-12-15T14:04:00Z")?,
        &herdr,
        &StaticAdapter::ok(s2),
        &codexbar,
        &live_dispatcher,
    )?;
    assert_eq!(live_pass1.mode, RunMode::Live);
    assert_eq!(live_pass1.status, RunStatus::BaselineInitialized);
    assert_eq!(live_pass1.counters.events_detected, 0);
    assert_eq!(live_pass1.counters.decisions_needed, 0);
    assert_eq!(live_pass1.counters.wakeups, 0);
    assert!(live_dispatcher.batches().is_empty());

    let live_state = live_store.load_state()?.ok_or("expected live state")?;
    assert!(live_state.decisions().is_empty());
    assert!(live_state.history().is_empty());
    assert_eq!(
        live_state
            .adapter_memory(AdapterId::Github)
            .map(|memory| memory
                .events
                .keys()
                .filter(|event| matches!(event, EventId::Comment { .. }))
                .count()),
        Some(1)
    );
    assert_eq!(dry_store.load_state()?, Some(dry_before_switch));

    let live_pass2 = run_pass(
        &live_store,
        ts("2026-12-15T14:06:00Z")?,
        &herdr,
        &StaticAdapter::ok(s3),
        &codexbar,
        &live_dispatcher,
    )?;
    assert_eq!(live_pass2.status, RunStatus::Evaluated);
    assert_eq!(live_pass2.counters.events_detected, 1);
    assert_eq!(live_pass2.counters.decisions_created, 1);
    assert_eq!(live_pass2.counters.decisions_needed, 1);
    assert_eq!(live_pass2.counters.wakeups, 1);
    assert_eq!(
        live_pass2.new_events.first().map(ToString::to_string),
        Some("github:acme/service#10:comment=c-real-2".to_owned())
    );
    Ok(())
}
