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
        DecisionKind::parse("review_requested")?,
        vec![
            original
                .pull_requests()
                .first()
                .ok_or("pr")?
                .head_event_id(),
        ],
        NonEmptyText::parse("Review requested")?,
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

#[test]
fn old_pr_stalls_are_retired_while_current_review_requests_notify_once()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("needed-review")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = ts("2026-12-15T14:00:00Z")?;
    let mut snapshot = serde_json::to_value(pr_snapshot(&at, vec![], vec![], vec![])?)?;
    let pr = snapshot
        .pointer_mut("/pull_requests/0")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("PR fixture")?;
    pr.insert(
        "requested_reviewers".to_owned(),
        serde_json::json!(["acme-user"]),
    );
    let current: AdapterResult = serde_json::from_value(snapshot.clone())?;
    let old = seed_legacy_pr_stalls(&store, &current, &at)?;
    let server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(204, "No Content", "")])?;
    let dispatcher = dispatcher_for_server(
        &server.url("/hook"),
        &ephemeral_test_key("review"),
        Duration::from_secs(5),
    )?;
    let herdr = StaticHerdr::ok()?;
    let mut planning = scheduling::policy();
    planning.webhook_retry.max_attempts = std::num::NonZeroU32::MIN;
    let policies = agent_supervisor_runtime::run::RunPolicies {
        planning,
        ..agent_supervisor_runtime::run::RunPolicies::default()
    };
    let run = |time, adapter| -> Result<RunReport, Box<dyn Error>> {
        Ok(agent_supervisor_runtime::run::run_pass_with_planning(
            &store,
            ts(time)?,
            &herdr,
            &[&StubAdapter::ok(adapter)],
            &StubCodexbar::codex_eligible(),
            &dispatcher,
            &policies,
        )?)
    };
    let report = run("2026-12-15T14:12:00Z", current.clone())?;
    assert_eq!(report.sent_decisions.len(), 1);
    assert!(old.iter().all(|id| report.obsoleted_decisions.contains(id)));
    let id = report.sent_decisions.first().ok_or("review id")?;
    let persisted = store.load_state()?.ok_or("state")?;
    let review = persisted.active_decision(id).ok_or("review decision")?;
    assert_eq!(review.kind().as_str(), "review_requested");
    let context = review.human_context().ok_or("review context")?;
    assert_eq!(context.work_id.as_str(), "github:acme/service#42");
    assert!(context.question.is_none());

    let later = run("2026-12-15T14:45:00Z", current.clone())?;
    assert!(later.sent_decisions.is_empty());
    let persisted = store.load_state()?.ok_or("state")?;
    let awaiting = persisted.active_decision(id).ok_or("awaiting review")?;
    assert_eq!(awaiting.status(), DecisionStatus::AwaitingHuman);

    let next = run("2026-12-15T14:46:00Z", current)?;
    assert!(next.sent_decisions.is_empty());
    assert!(next.created_decisions.is_empty());
    let reloaded = store.load_state()?.ok_or("state after next pass")?;
    assert_eq!(reloaded.active_decision(id), Some(awaiting));
    assert_eq!(server.requests().len(), 1);

    *snapshot
        .pointer_mut("/pull_requests/0/requested_reviewers")
        .ok_or("reviewers")? = serde_json::json!([]);
    let removed = run("2026-12-15T18:12:00Z", serde_json::from_value(snapshot)?)?;
    assert!(removed.obsoleted_decisions.contains(id));
    assert!(removed.sent_decisions.is_empty());
    let persisted = store.load_state()?.ok_or("state")?;
    assert!(
        !persisted
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "declared_blocked")
    );
    Ok(())
}

fn seed_legacy_pr_stalls(
    store: &StateStore,
    adapter: &AdapterResult,
    at: &Timestamp,
) -> Result<Vec<DecisionId>, Box<dyn Error>> {
    let event = adapter.pull_requests().first().ok_or("PR")?.head_event_id();
    let mut state = agent_supervisor_store::store::MachineState::empty(RunMode::Live, at.clone());
    state.upsert_adapter(adapter.clone());
    let mut old = Vec::new();
    for (name, kind, delivered, waiting) in [
        ("pending-stall", "declared_blocked", false, false),
        ("pending-alert", "workflow_human", true, false),
        ("sent-alert", "workflow_human", true, false),
        ("waiting-alert", "workflow_human", true, true),
    ] {
        let id = DecisionId::parse(name)?;
        state.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse(kind)?,
            vec![event.clone()],
            NonEmptyText::parse("Old stall notification")?,
            at.clone(),
        )?)?;
        if delivered {
            state.mark_decision_sent(&id, at.clone())?;
        }
        if name == "pending-alert" {
            state.requeue_decision_pending(
                &id,
                at.clone(),
                NonEmptyText::parse("Missing acknowledgement")?,
            )?;
        }
        if waiting {
            state.await_decision_human(&id, at.clone(), NonEmptyText::parse("Waiting")?)?;
        }
        old.push(id);
    }
    save(store, &state)?;
    Ok(old)
}
