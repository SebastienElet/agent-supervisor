use std::error::Error;

use agent_supervisor_domain::{NonEmptyText, PartialError, PartialErrorScope, RepositoryId};
use agent_supervisor_runtime::run::DisabledWakeupDispatcher;
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunLockAcquisition,
    RunMode,
};

use super::super::{
    StaticAdapter, StaticHerdr, StubCodexbar, TempRoot, adapter_result, run_pass, ticket, ts,
};

#[test]
fn closed_or_absent_ticket_obsoletes_active_sent_decision_unless_degraded()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "closed-ticket-obsoletes-sent")?;
    let store = tmp.store(RunMode::Live);
    let t0 = "2026-12-15T14:00:00Z";
    let t1 = "2026-12-15T14:02:00Z";
    let t2 = "2026-12-15T14:04:00Z";
    let open_ticket = ticket("42", "open", t0)?;
    let sent_id = DecisionId::parse("sent-issue-42")?;

    let mut machine = MachineState::empty(RunMode::Live, ts(t0)?);
    machine.upsert_adapter(adapter_result(
        t0,
        Vec::new(),
        vec![open_ticket.clone()],
        Vec::new(),
    )?);
    machine.insert_pending_decision(DecisionRecord::new_pending(
        sent_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![open_ticket.event_id()],
        NonEmptyText::parse("Eligible issue acme/service#42")?,
        ts(t0)?,
    )?)?;
    machine.mark_decision_sent(&sent_id, ts(t0)?)?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    lock.save_state(&machine)?;
    lock.release()?;

    let degraded_adapter = adapter_result(
        t1,
        Vec::new(),
        Vec::new(),
        vec![PartialError::new(
            PartialErrorScope::GithubIssues {
                repository: RepositoryId::parse("acme/service")?,
            },
            None,
            NonEmptyText::parse("Issues query degraded")?,
        )],
    )?;
    let degraded_report = run_pass(
        &store,
        ts(t1)?,
        &StaticHerdr::ok()?,
        &StaticAdapter::ok(degraded_adapter),
        &StubCodexbar::all_unavailable(),
        &DisabledWakeupDispatcher,
    )?;
    assert!(!degraded_report.obsoleted_decisions.contains(&sent_id));
    let after_degraded = store.load_state()?.ok_or("state after degraded")?;
    assert_eq!(
        after_degraded
            .active_decision(&sent_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );

    let closed_adapter = adapter_result(t2, Vec::new(), Vec::new(), Vec::new())?;
    let closed_report = run_pass(
        &store,
        ts(t2)?,
        &StaticHerdr::ok()?,
        &StaticAdapter::ok(closed_adapter),
        &StubCodexbar::all_unavailable(),
        &DisabledWakeupDispatcher,
    )?;
    assert!(closed_report.obsoleted_decisions.contains(&sent_id));
    let after_closed = store.load_state()?.ok_or("state after closed")?;
    assert!(after_closed.active_decision(&sent_id).is_none());
    assert_eq!(
        after_closed
            .historical_decision(&sent_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}
