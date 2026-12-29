use std::error::Error;

use agent_supervisor_store::store::{DecisionRecord, DecisionStatus};

use crate::runtime_support::herdr::StaticHerdr;

use super::{Harness, eligible_issue};

#[test]
fn unclaimed_issue_start_retries_at_30_minutes_under_original_id_without_second_slot()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let herdr = StaticHerdr::ok()?;
    let ticket = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;

    let baseline = h.pass("2026-12-15T14:00:00Z", &herdr, vec![ticket.clone()])?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    let decision_id = baseline
        .pending_decisions
        .first()
        .ok_or("baseline decision")?
        .clone();

    let first = h.pass("2026-12-15T14:02:00Z", &herdr, vec![ticket.clone()])?;
    assert_eq!(first.sent_decisions, vec![decision_id.clone()]);
    assert_eq!(first.plan.as_ref().ok_or("plan")?.capacity.active.used, 0);
    assert_eq!(h.deliveries().len(), 1);
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );

    let before_timeout = h.pass("2026-12-15T14:31:00Z", &herdr, vec![ticket.clone()])?;
    assert!(before_timeout.sent_decisions.is_empty());
    assert_eq!(h.deliveries().len(), 1);
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );

    let retry = h.pass("2026-12-15T14:32:00Z", &herdr, vec![ticket.clone()])?;
    assert_eq!(retry.sent_decisions, vec![decision_id.clone()]);
    assert_eq!(retry.plan.as_ref().ok_or("plan")?.capacity.active.used, 0);
    let deliveries = h.deliveries();
    assert_eq!(deliveries.len(), 2);
    let second = deliveries.get(1).ok_or("second delivery")?;
    let meta = second.decisions.first().ok_or("retry meta")?;
    assert_eq!(meta.id, decision_id.as_str());
    assert_eq!(meta.attempt, 2);

    let after_retry = h.pass("2026-12-15T14:52:00Z", &herdr, vec![ticket])?;
    assert!(after_retry.sent_decisions.is_empty());
    assert_eq!(h.deliveries().len(), 2);
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    Ok(())
}
