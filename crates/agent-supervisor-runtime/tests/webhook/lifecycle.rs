use super::*;

pub fn save(
    store: &StateStore,
    state: &agent_supervisor_store::store::MachineState,
) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(state)?;
    lock.release()?;
    Ok(())
}

#[test]
fn closed_pr_decisions_are_archived_before_delivery_regardless_of_status_or_kind()
-> Result<(), Box<dyn Error>> {
    for pr_state in ["merged", "closed", "absent"] {
        for status in ["pending", "sent", "claimed", "awaiting_human"] {
            for kind in [
                "declared_blocked",
                "ci_failure",
                "review_changes_requested",
                "pr_comment",
                "workflow_human",
            ] {
                let tmp = TempDir::new("closed-pr")?;
                let store = StateStore::new(tmp.path(), RunMode::Live);
                let at = ts("2026-12-15T14:00:00Z")?;
                let snapshot = pr_snapshot(&at, Vec::new(), Vec::new(), Vec::new())?;
                let mut state =
                    agent_supervisor_store::store::MachineState::empty(RunMode::Live, at.clone());
                state.upsert_adapter(snapshot.clone());
                let id = DecisionId::parse("stale-alert")?;
                state.insert_pending_decision(DecisionRecord::new_pending(
                    id.clone(),
                    DecisionKind::parse(kind)?,
                    vec![
                        snapshot
                            .pull_requests()
                            .first()
                            .ok_or("pr")?
                            .head_event_id(),
                    ],
                    NonEmptyText::parse("Old PR alert")?,
                    at.clone(),
                )?)?;
                if status != "pending" {
                    state.mark_decision_sent(&id, at.clone())?;
                }
                if status == "claimed" {
                    state.mark_decision_claimed(
                        &id,
                        NonZeroU64::new(1).ok_or("claim")?,
                        at.clone(),
                    )?;
                }
                if status == "awaiting_human" {
                    crate::retry_limits::exhaust(&mut state, &store, &at)?;
                }
                save(&store, &state)?;
                let mut value = serde_json::to_value(snapshot)?;
                if pr_state == "absent" {
                    *value.get_mut("pull_requests").ok_or("pull requests")? = serde_json::json!([]);
                } else {
                    *value.pointer_mut("/pull_requests/0/state").ok_or("state")? =
                        serde_json::json!(pr_state);
                }
                let server = LocalWebhookServer::start(Vec::new())?;
                let dispatcher = dispatcher_for_server(
                    &server.url("/hook"),
                    &ephemeral_test_key("lifecycle"),
                    Duration::from_secs(5),
                )?;
                let report = run_pass(
                    &store,
                    ts("2026-12-15T14:01:00Z")?,
                    &StaticHerdr::ok()?,
                    &StubAdapter::ok(serde_json::from_value(value)?),
                    &StubCodexbar::codex_eligible(),
                    &dispatcher,
                )?;
                assert!(
                    report.obsoleted_decisions.contains(&id),
                    "{pr_state}/{status}/{kind}"
                );
                assert_eq!(report.counters.wakeups, 0);
                assert!(server.requests().is_empty());
                let persisted = store.load_state()?.ok_or("state")?;
                assert!(persisted.active_decision(&id).is_none());
                assert_eq!(
                    persisted
                        .historical_decision(&id)
                        .map(DecisionRecord::status),
                    Some(DecisionStatus::Obsolete)
                );
            }
        }
    }
    Ok(())
}

#[test]
fn unacknowledged_decisions_stop_requeueing_after_three_deliveries() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("bounded-retries")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = ts("2026-12-15T14:00:00Z")?;
    let snapshot = pr_snapshot(&at, Vec::new(), Vec::new(), Vec::new())?;
    let mut state = agent_supervisor_store::store::MachineState::empty(RunMode::Live, at.clone());
    let id = DecisionId::parse("bounded")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("declared_blocked")?,
        vec![
            snapshot
                .pull_requests()
                .first()
                .ok_or("pr")?
                .head_event_id(),
        ],
        NonEmptyText::parse("Human input required")?,
        at.clone(),
    )?)?;
    let clock = ManualClock::new(at);
    for _ in 0..3 {
        state.mark_decision_sent(&id, clock.now()?)?;
        let summary = reconcile_unacknowledged_sent(
            &mut state,
            store.paths(),
            &clock.advance(DEFAULT_SENT_ACK_TIMEOUT)?,
            DEFAULT_SENT_ACK_TIMEOUT,
        )?;
        if summary.requeued_decisions.is_empty() {
            break;
        }
    }
    assert_ne!(
        state.active_decision(&id).map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    Ok(())
}

#[test]
fn degraded_pr_reads_preserve_active_alerts_until_a_complete_refresh() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("degraded-lifecycle")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = ts("2026-12-15T14:00:00Z")?;
    let original = pr_snapshot(&at, Vec::new(), Vec::new(), Vec::new())?;
    let id = DecisionId::parse("blocked-degraded")?;
    let mut state = agent_supervisor_store::store::MachineState::empty(RunMode::Live, at.clone());
    state.upsert_adapter(original.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("declared_blocked")?,
        vec![
            original
                .pull_requests()
                .first()
                .ok_or("pr")?
                .head_event_id(),
        ],
        NonEmptyText::parse("Blocked")?,
        at.clone(),
    )?)?;
    state.mark_decision_sent(&id, at)?;
    save(&store, &state)?;
    let mut value = serde_json::to_value(original)?;
    *value.get_mut("pull_requests").ok_or("pull requests")? = serde_json::json!([]);
    *value.get_mut("partial_errors").ok_or("partial errors")? =
        serde_json::to_value(vec![PartialError::new(
            PartialErrorScope::Adapter,
            None,
            NonEmptyText::parse("Unavailable")?,
        )])?;
    let server = LocalWebhookServer::start(Vec::new())?;
    let dispatcher = dispatcher_for_server(
        &server.url("/hook"),
        &ephemeral_test_key("degraded"),
        Duration::from_secs(5),
    )?;
    let report = run_pass(
        &store,
        ts("2026-12-15T14:01:00Z")?,
        &StaticHerdr::ok()?,
        &StubAdapter::ok(serde_json::from_value(value.clone())?),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert!(report.obsoleted_decisions.is_empty());
    assert_eq!(
        store
            .load_state()?
            .ok_or("state")?
            .active_decision(&id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    *value.get_mut("partial_errors").ok_or("partial errors")? = serde_json::json!([]);
    let report = run_pass(
        &store,
        ts("2026-12-15T14:02:00Z")?,
        &StaticHerdr::ok()?,
        &StubAdapter::ok(serde_json::from_value(value)?),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(report.obsoleted_decisions, vec![id]);
    assert!(server.requests().is_empty());
    Ok(())
}
