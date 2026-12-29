use std::error::Error;

use agent_supervisor_process::route::Agent;
use agent_supervisor_runtime::run::{
    KIND_CI_FAILURE, KIND_CI_PASSED, KIND_PR_APPROVED, KIND_PR_COMMENT, KIND_PR_TASK,
    KIND_REVIEW_CHANGES_REQUESTED,
};
use agent_supervisor_store::store::{DecisionStatus, RunMode};

use crate::runtime_support::{
    adapter::RecordingDispatcher, codexbar::StubCodexbar, temp_root::TempRoot,
};

use super::{super::run_with_result, reevaluation_snapshots};

#[test]
fn pending_decisions_are_reevaluated_before_send_and_obsoleted_when_unjustified()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "reevaluate-before-send")?;
    let store = tmp.store(RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let [s0, s1, s2] = reevaluation_snapshots()?;

    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        s0,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    let pass2 = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        s1,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    assert_eq!(pass2.counters.events_detected, 4);
    assert_eq!(pass2.counters.decisions_created, 4);
    assert_eq!(pass2.counters.wakeups, 0);
    assert!(dispatcher.batches().is_empty());
    let old_pending_ids = pass2.pending_decisions;

    let pass3 = run_with_result(
        &store,
        "2026-12-15T14:05:00Z",
        s2,
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(pass3.counters.events_detected, 4);
    assert_eq!(pass3.counters.decisions_obsoleted, 4);
    assert_eq!(pass3.counters.decisions_created, 3);
    assert_eq!(pass3.counters.decisions_needed, 3);
    assert_eq!(pass3.counters.wakeups, 1);

    let batches = dispatcher.batches();
    let sent_batch = batches.first().ok_or("expected one wakeup batch")?;
    assert_eq!(batches.len(), 1);
    assert_eq!(sent_batch.route.agent, Agent::Codex);
    let sent_kinds: Vec<&str> = sent_batch
        .decisions
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(sent_kinds.len(), 3);
    assert!(sent_kinds.contains(&KIND_CI_PASSED));
    assert!(sent_kinds.contains(&KIND_PR_APPROVED));
    assert!(sent_kinds.contains(&KIND_PR_COMMENT));
    for obsolete_id in &old_pending_ids {
        assert!(!sent_batch.decisions.iter().any(|d| d.id() == obsolete_id));
    }

    let persisted = store.load_state()?.ok_or("expected state.json")?;
    let obsolete_kinds: Vec<&str> = persisted
        .history()
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(obsolete_kinds.len(), 4);
    assert!(obsolete_kinds.contains(&KIND_CI_FAILURE));
    assert!(obsolete_kinds.contains(&KIND_REVIEW_CHANGES_REQUESTED));
    assert!(obsolete_kinds.contains(&KIND_PR_COMMENT));
    assert!(obsolete_kinds.contains(&KIND_PR_TASK));
    assert!(
        persisted
            .history()
            .iter()
            .all(|d| d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}
