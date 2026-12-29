use std::error::Error;

use agent_supervisor_domain::AgentStatus;
use agent_supervisor_planning::Reason;
use agent_supervisor_store::store::DecisionStatus;

use crate::runtime_support::herdr::StaticHerdr;

use super::{
    Harness, eligible_issue, herdr_with_active_issue, herdr_with_agent, issue_with_labels,
};

#[test]
fn timeout_rechecks_pr_session_and_eligibility() -> Result<(), Box<dyn Error>> {
    {
        let h = Harness::new()?;
        let herdr = StaticHerdr::ok()?;
        let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
        h.pass("2026-12-15T14:00:00Z", &herdr, vec![open.clone()])?;
        let sent = h.pass("2026-12-15T14:02:00Z", &herdr, vec![open])?;
        let id = sent.sent_decisions.first().ok_or("id")?.clone();
        let with_pr = eligible_issue("2026-12-15T14:00:00Z", "open", true)?;
        let after = h.pass("2026-12-15T14:32:00Z", &herdr, vec![with_pr])?;
        assert!(after.sent_decisions.is_empty());
        assert!(after.obsoleted_decisions.contains(&id));
        assert_eq!(h.deliveries().len(), 1);
    }

    {
        let h = Harness::new()?;
        let empty = StaticHerdr::ok()?;
        let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
        h.pass("2026-12-15T14:00:00Z", &empty, vec![open.clone()])?;
        h.pass("2026-12-15T14:02:00Z", &empty, vec![open.clone()])?;
        let active = herdr_with_active_issue("acme-corp/service#11")?;
        let after = h.pass("2026-12-15T14:32:00Z", &active, vec![open])?;
        assert!(after.sent_decisions.is_empty());
        assert_eq!(h.deliveries().len(), 1);
        assert!(
            after
                .plan
                .ok_or("plan")?
                .items
                .iter()
                .any(|item| item.reason == Reason::ActiveSession)
        );
    }

    {
        let h = Harness::new()?;
        let herdr = StaticHerdr::ok()?;
        let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
        h.pass("2026-12-15T14:00:00Z", &herdr, vec![open.clone()])?;
        let sent = h.pass("2026-12-15T14:02:00Z", &herdr, vec![open])?;
        let id = sent.sent_decisions.first().ok_or("id")?.clone();
        let no_agent = issue_with_labels(
            "2026-12-15T14:00:00Z",
            "open",
            false,
            vec!["no-agent".to_owned()],
        )?;
        let after = h.pass("2026-12-15T14:32:00Z", &herdr, vec![no_agent])?;
        assert!(after.sent_decisions.is_empty());
        assert!(after.obsoleted_decisions.contains(&id));
        assert_eq!(h.deliveries().len(), 1);
    }
    Ok(())
}

#[test]
fn timeout_rechecks_unmarked_traces() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let empty = StaticHerdr::ok()?;
    let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
    h.pass("2026-12-15T14:00:00Z", &empty, vec![open.clone()])?;
    let sent = h.pass("2026-12-15T14:02:00Z", &empty, vec![open.clone()])?;
    let id = sent.sent_decisions.first().ok_or("id")?.clone();
    let done_herdr = herdr_with_agent(
        "ws-issue-11",
        AgentStatus::Done,
        Some("acme-corp/service#11"),
    )?;
    let after = h.pass("2026-12-15T14:32:00Z", &done_herdr, vec![open])?;
    assert!(after.sent_decisions.is_empty());
    assert_eq!(h.deliveries().len(), 1);
    let persisted = h.store.load_state()?.ok_or("state")?;
    let decision = persisted.active_decision(&id).ok_or("awaiting human")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    let reason = decision
        .transitions()
        .last()
        .and_then(|t| t.reason())
        .map(|r| r.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    assert!(reason.contains("trace") || reason.contains("uncertain"));
    assert!(reason.contains("relaunch"));
    Ok(())
}
