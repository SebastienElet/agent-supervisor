use std::error::Error;

use agent_supervisor_store::store::{DecisionStatus, RunMode};

use crate::runtime_support::{
    adapter::RecordingDispatcher, codexbar::StubCodexbar, temp_root::TempRoot,
};

use super::{
    super::{adapter_result, pr_open, run_with_result},
    reevaluation_snapshots,
};

#[test]
fn dry_run_sent_decisions_are_not_replayed_and_are_obsoleted_when_unjustified()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "dry-run-no-replay")?;
    let store = tmp.store(RunMode::DryRun);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let [baseline, justified, resolved] = reevaluation_snapshots()?;

    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        baseline,
        &codexbar,
        &dispatcher,
    )?;
    let sent = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        justified.clone(),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(sent.sent_decisions.len(), 4);
    let simulated = store.load_state()?.ok_or("expected simulated state")?;

    for at in [
        "2026-12-15T14:31:59Z",
        "2026-12-15T14:32:00Z",
        "2026-12-15T15:02:00Z",
    ] {
        let unchanged = run_with_result(&store, at, justified.clone(), &codexbar, &dispatcher)?;
        assert_eq!(unchanged.counters.events_detected, 0);
        assert_eq!(unchanged.counters.wakeups, 0, "unexpected replay at {at}");
        assert!(unchanged.pending_decisions.is_empty());
        assert!(unchanged.sent_decisions.is_empty());
        let persisted = store.load_state()?.ok_or("expected simulated state")?;
        assert_eq!(persisted.decisions(), simulated.decisions());
    }

    let changed = run_with_result(
        &store,
        "2026-12-15T15:04:00Z",
        resolved,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(changed.counters.events_detected, 4);
    assert_eq!(changed.counters.decisions_obsoleted, 4);
    assert_eq!(changed.counters.wakeups, 1);
    assert_eq!(changed.sent_decisions.len(), 3);
    for id in &sent.sent_decisions {
        assert!(changed.obsoleted_decisions.contains(id));
        assert!(!changed.sent_decisions.contains(id));
    }

    let obsolete = run_with_result(
        &store,
        "2026-12-15T15:06:00Z",
        adapter_result(
            "2026-12-15T15:06:00Z",
            vec![
                pr_open(42, 'a', "2026-12-15T15:06:00Z")?
                    .draft(true)
                    .build()?,
            ],
            Vec::new(),
            Vec::new(),
        )?,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(obsolete.counters.events_detected, 0);
    assert_eq!(obsolete.counters.decisions_obsoleted, 3);
    assert_eq!(obsolete.counters.wakeups, 0);
    let persisted = store.load_state()?.ok_or("expected obsolete state")?;
    assert!(persisted.decisions().is_empty());
    assert_eq!(persisted.history().len(), 7);
    assert!(
        persisted
            .history()
            .iter()
            .all(|decision| decision.status() == DecisionStatus::Obsolete)
    );
    assert!(dispatcher.batches().is_empty());
    Ok(())
}
