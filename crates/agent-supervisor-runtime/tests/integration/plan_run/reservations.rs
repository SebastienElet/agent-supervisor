use super::*;
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};

#[test]
fn restart_on_legacy_dead_reservation_and_execution_can_dispatch() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    let mut state = h.store.load_state()?.ok_or("state")?;
    let origin = state.decisions().first().ok_or("decision")?.clone();
    state.mark_decision_sent(origin.id(), state.updated_at().clone())?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        DecisionId::parse("old-start-alert")?,
        DecisionKind::parse("dispatch_start_unverified")?,
        origin.event_ids().to_vec(),
        agent_supervisor_domain::NonEmptyText::parse("Unverified start")?,
        state.updated_at().clone(),
    )?)?;
    let mut legacy = serde_json::to_value(state)?;
    let legacy_adapter = source.collect(None, Timestamp::parse("2026-12-15T14:00:00Z")?)?;
    let object = legacy.as_object_mut().ok_or("state")?;
    object.remove("adapter_memory");
    object.insert("adapters".into(), json!({"github":legacy_adapter}));
    let planning = legacy
        .get_mut("planning")
        .and_then(Value::as_object_mut)
        .ok_or("planning")?;
    planning.insert("reservations".into(), json!({"acme-corp/service#1":{"delivery":"Starting","candidate_id":origin.id(),"work_id":"acme-corp/service#1","repository":"acme-corp/service","reserved_at":"2026-12-15T14:00:00Z","active":true}}));
    planning.insert("executions".into(), json!({"acme-corp/service#1":{"decision_id":origin.id(),"workflow":"ticket","step":"start","terminal_id":"dead-terminal","before_seq":0,"before_completion":null,"submitted":true,"verified":false,"expects_pr":true}}));
    fs::write(h.store.paths().state_file(), serde_json::to_vec(&legacy)?)?;
    assert!(h.store.load_state()?.is_some());
    let report = h.pass(14, &source, &dispatcher)?;
    assert_eq!(report.sent_decisions.len(), 1);
    assert_eq!(report.plan.ok_or("plan")?.capacity.active.used, 0);
    assert_eq!(dispatcher.calls.get(), 1);
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(state.adapters().is_empty());
    assert_eq!(
        state
            .adapter_memory(AdapterId::Github)
            .ok_or("memory")?
            .tickets()
            .count(),
        1
    );
    let saved: Value = serde_json::from_slice(&fs::read(h.store.paths().state_file())?)?;
    assert!(saved.get("adapters").is_none());
    assert!(saved.pointer("/planning/reservations").is_none());
    assert!(state.planning().executions.is_empty());
    assert!(state.planning().reservations.is_empty());
    assert!(state.historical_decision(origin.id()).is_some());
    assert!(
        state
            .historical_decision(&DecisionId::parse("old-start-alert")?)
            .is_some()
    );
    Ok(())
}
