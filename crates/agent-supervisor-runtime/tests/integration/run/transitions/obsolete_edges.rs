use std::error::Error;

use agent_supervisor_domain::{
    AdapterResult, CiConclusion, NonEmptyText, PullRequest, ReviewDecision,
};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, KIND_CI_PASSED, KIND_PR_APPROVED, KIND_TICKET_UPDATE,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, RunLockAcquisition, RunMode,
};

use crate::runtime_support::{codexbar::StubCodexbar, temp_root::TempRoot, ts};

use super::super::{adapter_result, ci_done, ci_running, pr_open, review, run_with_result, ticket};

fn pr7_completed(updated_at: &str, is_draft: bool) -> Result<PullRequest, Box<dyn Error>> {
    pr_open(7, 'a', updated_at)?
        .draft(is_draft)
        .ci(ci_done(
            "ci-1",
            "build",
            1,
            CiConclusion::Success,
            "2026-12-15T14:02:00Z",
        )?)
        .review(review(
            "rev-app",
            "bob",
            ReviewDecision::Approved,
            "2026-12-15T14:02:00Z",
        )?)
        .build()
}

fn draft_and_ticket_snapshots() -> Result<[AdapterResult; 3], Box<dyn Error>> {
    let s0 = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![
            pr_open(7, 'a', "2026-12-15T14:00:00Z")?
                .ci(ci_running("ci-1", "build", 1, "2026-12-15T14:00:00Z")?)
                .build()?,
        ],
        vec![ticket("10", "open", "2026-12-15T13:50:00Z")?],
        Vec::new(),
    )?;
    let s1 = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![pr7_completed("2026-12-15T14:02:00Z", false)?],
        vec![ticket("10", "open", "2026-12-15T14:01:00Z")?],
        Vec::new(),
    )?;
    let s2 = adapter_result(
        "2026-12-15T14:05:00Z",
        vec![pr7_completed("2026-12-15T14:05:00Z", true)?],
        vec![ticket("10", "closed", "2026-12-15T14:04:00Z")?],
        Vec::new(),
    )?;
    Ok([s0, s1, s2])
}

#[test]
fn obsoletes_pending_decisions_on_pr_draft_ticket_close_and_preserves_unknown_kinds()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "obsolete-edge-cases")?;
    let store = tmp.store(RunMode::DryRun);
    let codexbar = StubCodexbar::all_unavailable();
    let dispatcher = DisabledWakeupDispatcher;
    let [s0, s1, s2] = draft_and_ticket_snapshots()?;

    let _ = run_with_result(&store, "2026-12-15T14:00:00Z", s0, &codexbar, &dispatcher)?;
    let pass2 = run_with_result(&store, "2026-12-15T14:02:00Z", s1, &codexbar, &dispatcher)?;
    assert_eq!(pass2.counters.decisions_created, 3);

    {
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("expected dry-run lock".into());
        };
        let mut state = lock.load_state()?.ok_or("expected state")?;
        let custom_event = ticket("10", "open", "2026-12-15T14:01:00Z")?.event_id();
        state.insert_pending_decision(DecisionRecord::new_pending(
            DecisionId::parse("declared-blocked-custom")?,
            DecisionKind::parse("declared_blocked")?,
            vec![custom_event],
            NonEmptyText::parse("Custom future decision kind")?,
            ts("2026-12-15T14:02:00Z")?,
        )?)?;
        lock.save_state(&state)?;
        lock.release()?;
    }

    let pass3 = run_with_result(&store, "2026-12-15T14:05:00Z", s2, &codexbar, &dispatcher)?;
    assert_eq!(pass3.counters.decisions_obsoleted, 3);
    assert_eq!(pass3.counters.decisions_created, 0);
    assert_eq!(pass3.counters.decisions_needed, 1);
    assert_eq!(
        pass3.pending_decisions,
        vec![DecisionId::parse("declared-blocked-custom")?]
    );

    let persisted = store.load_state()?.ok_or("expected dry-run state")?;
    let obsolete_kinds: Vec<&str> = persisted
        .history()
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert!(obsolete_kinds.contains(&KIND_CI_PASSED));
    assert!(obsolete_kinds.contains(&KIND_PR_APPROVED));
    assert!(obsolete_kinds.contains(&KIND_TICKET_UPDATE));
    Ok(())
}
