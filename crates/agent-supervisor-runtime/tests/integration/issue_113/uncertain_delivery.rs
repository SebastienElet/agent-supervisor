use std::error::Error;

use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::{
    observations::Observations,
    projection::{decision_rows, queue_rows},
};

use crate::runtime_support::{adapter::RecordingDispatcher, herdr::StaticHerdr, ts};

use super::{Harness, eligible_issue};

#[test]
fn uncertain_delivery_and_pending_lease_expose_reason_and_prevent_duplicate_dispatch()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let herdr = StaticHerdr::ok()?;
    let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
    let baseline = h.pass("2026-12-15T14:00:00Z", &herdr, vec![open.clone()])?;
    let id = baseline.pending_decisions.first().ok_or("id")?.clone();

    let failing = RecordingDispatcher::failing_dispatch("connection reset after request write");
    assert!(
        h.pass_with_dispatcher("2026-12-15T14:02:00Z", &herdr, vec![open.clone()], &failing)
            .is_err()
    );

    let waiting = h.pass("2026-12-15T14:14:00Z", &herdr, vec![open])?;
    assert!(waiting.sent_decisions.is_empty());
    assert_eq!(h.deliveries().len(), 0);
    let plan = waiting.plan.as_ref().ok_or("plan")?;
    let item = plan
        .items
        .iter()
        .find(|item| item.candidate.id == id.as_str())
        .ok_or("planned item")?;
    assert_eq!(item.reason, Reason::Retry);
    assert_eq!(item.next_retry_at, Some(ts("2026-12-15T14:32:00Z")?));
    let explanation = item.explanation.to_ascii_lowercase();
    assert!(
        explanation.contains("uncertain"),
        "expected uncertain reason in `{}`",
        item.explanation
    );
    assert!(
        explanation.contains("relaunch"),
        "expected recovery action in `{}`",
        item.explanation
    );

    let persisted = h.store.load_state()?.ok_or("state")?;
    let observations = Observations::load(h.store.paths())?;
    let rows = decision_rows(
        &persisted,
        &h.store,
        &ts("2026-12-15T14:14:00Z")?,
        &observations,
    )?;
    let row = rows
        .iter()
        .find(|row| row.id == id.as_str())
        .ok_or("decision row")?;
    assert!(
        row.pending_blocker
            .is_some_and(|b| b.to_ascii_lowercase().contains("uncertain"))
    );
    assert_eq!(row.next_retry_at, Some(ts("2026-12-15T14:32:00Z")?));
    let mut live_state = persisted;
    live_state.set_live_adapters(&observations.adapters);
    let queue = queue_rows(&live_state, &rows);
    let qrow = queue.first().ok_or("queue row")?;
    assert!(
        qrow.waiting_for.to_ascii_lowercase().contains("relaunch"),
        "expected recovery action in `{}`",
        qrow.waiting_for
    );
    Ok(())
}
