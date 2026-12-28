use super::*;

#[test]
fn decision_identifiers_and_kinds_enforce_safe_canonical_formats() -> Result<(), Box<dyn Error>> {
    for valid in ["dec-1", "DEC_2026.01", "a", "01JABC-xyz_9"] {
        assert_eq!(DecisionId::parse(valid)?.as_str(), valid);
    }
    for invalid in [
        "",
        ".hidden",
        "..",
        "a..b",
        "../escape",
        "dir/file",
        "dir\\file",
        "with space",
        "-leading-dash",
        "_leading-underscore",
        "line\nbreak",
    ] {
        assert!(
            DecisionId::parse(invalid).is_err(),
            "expected DecisionId `{invalid}` to be rejected"
        );
    }

    for valid in ["handle_pr", "relaunch-agent", "ask_human2"] {
        assert_eq!(DecisionKind::parse(valid)?.as_str(), valid);
    }
    for invalid in ["", "HandlePr", "1numeric", "with space", "a/b"] {
        assert!(
            DecisionKind::parse(invalid).is_err(),
            "expected DecisionKind `{invalid}` to be rejected"
        );
    }

    Ok(())
}

#[test]
fn decision_lifecycle_supports_pending_sent_claimed_requeue_handled_and_obsolete()
-> Result<(), Box<dyn Error>> {
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    state.upsert_adapter(sample_adapter_result("2026-12-15T14:00:00Z")?);

    let d1 = DecisionId::parse("dec-1")?;
    let d2 = DecisionId::parse("dec-2")?;
    let d3 = DecisionId::parse("dec-3")?;
    state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:00:00Z")?)?;
    state.insert_pending_decision(sample_decision("dec-2", "2026-12-15T14:01:00Z")?)?;
    state.insert_pending_decision(sample_decision("dec-3", "2026-12-15T14:02:00Z")?)?;

    state.mark_decision_sent(&d1, ts("2026-12-15T14:03:00Z")?)?;
    state.mark_decision_claimed(&d1, nz(1)?, ts("2026-12-15T14:04:00Z")?)?;
    state.requeue_decision_pending(
        &d1,
        ts("2026-12-15T14:25:00Z")?,
        text("Lease expired without action traces")?,
    )?;
    state.mark_decision_sent(&d1, ts("2026-12-15T14:26:00Z")?)?;
    state.mark_decision_claimed(&d1, nz(2)?, ts("2026-12-15T14:27:00Z")?)?;
    state.mark_decision_handled(
        &d1,
        ts("2026-12-15T14:30:00Z")?,
        Some(nz(2)?),
        Some(text("Comment posted and PR updated")?),
    )?;

    state.mark_decision_sent(&d2, ts("2026-12-15T14:03:00Z")?)?;
    state.mark_decision_handled(&d2, ts("2026-12-15T14:05:00Z")?, Some(nz(1)?), None)?;

    state.mark_decision_obsolete(
        &d3,
        ts("2026-12-15T14:06:00Z")?,
        text("PR merged before wake-up")?,
    )?;

    assert!(state.decisions().is_empty());
    assert_eq!(state.history().len(), 3);
    assert_eq!(
        state.historical_decision(&d1).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert_eq!(
        state
            .historical_decision(&d1)
            .and_then(DecisionRecord::last_claim_number),
        Some(nz(2)?)
    );
    assert_eq!(
        state.historical_decision(&d2).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert_eq!(
        state.historical_decision(&d3).map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );

    let serialized = serde_json::to_string_pretty(&state)?;
    let parsed: MachineState = serde_json::from_str(&serialized)?;
    assert_eq!(parsed, state);
    assert_eq!(parsed.schema_version(), STATE_SCHEMA_VERSION);

    Ok(())
}

#[test]
fn decision_lifecycle_rejects_invalid_transitions_regressions_and_duplicates()
-> Result<(), Box<dyn Error>> {
    assert!(matches!(
        DecisionRecord::new_pending(
            DecisionId::parse("empty-events")?,
            DecisionKind::parse("handle_pr")?,
            Vec::new(),
            text("No events")?,
            ts("2026-12-15T14:00:00Z")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));
    let ev = sample_event("IC_DUP")?;
    assert!(matches!(
        DecisionRecord::new_pending(
            DecisionId::parse("dup-events")?,
            DecisionKind::parse("handle_pr")?,
            vec![ev.clone(), ev],
            text("Duplicate events")?,
            ts("2026-12-15T14:00:00Z")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));

    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    let d1 = DecisionId::parse("dec-1")?;
    state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:00:00Z")?)?;

    assert!(matches!(
        state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:01:00Z")?),
        Err(StoreError::DuplicateDecision { .. })
    ));

    assert!(matches!(
        state.mark_decision_claimed(&d1, nz(1)?, ts("2026-12-15T14:01:00Z")?),
        Err(StoreError::InvalidTransition {
            from: "pending",
            to: "claimed"
        })
    ));
    assert!(matches!(
        state.mark_decision_handled(&d1, ts("2026-12-15T14:01:00Z")?, None, None),
        Err(StoreError::InvalidTransition {
            from: "pending",
            to: "handled"
        })
    ));

    assert!(matches!(
        state.mark_decision_sent(&d1, ts("2026-12-15T13:59:59Z")?),
        Err(StoreError::InvalidCombination { .. })
    ));

    state.mark_decision_sent(&d1, ts("2026-12-15T14:01:00Z")?)?;
    state.mark_decision_claimed(&d1, nz(2)?, ts("2026-12-15T14:02:00Z")?)?;
    assert!(matches!(
        state.mark_decision_handled(&d1, ts("2026-12-15T14:03:00Z")?, Some(nz(1)?), None),
        Err(StoreError::ClaimNumberNotIncreasing {
            previous: 2,
            attempted: 1
        })
    ));

    state.requeue_decision_pending(&d1, ts("2026-12-15T14:23:00Z")?, text("Lease expired")?)?;
    state.mark_decision_sent(&d1, ts("2026-12-15T14:24:00Z")?)?;
    assert!(matches!(
        state.mark_decision_claimed(&d1, nz(2)?, ts("2026-12-15T14:25:00Z")?),
        Err(StoreError::ClaimNumberNotIncreasing {
            previous: 2,
            attempted: 2
        })
    ));
    assert!(matches!(
        state.mark_decision_claimed(&d1, nz(1)?, ts("2026-12-15T14:25:00Z")?),
        Err(StoreError::ClaimNumberNotIncreasing {
            previous: 2,
            attempted: 1
        })
    ));

    state.mark_decision_obsolete(
        &d1,
        ts("2026-12-15T14:26:00Z")?,
        text("PR closed manually")?,
    )?;
    assert!(matches!(
        state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:27:00Z")?),
        Err(StoreError::DuplicateDecision { .. })
    ));
    assert!(matches!(
        state.mark_decision_sent(&d1, ts("2026-12-15T14:27:00Z")?),
        Err(StoreError::DecisionNotFound { .. })
    ));

    let mut terminal = state
        .historical_decision(&d1)
        .ok_or("expected dec-1 in history")?
        .clone();
    assert!(matches!(
        terminal.mark_sent(ts("2026-12-15T14:27:00Z")?),
        Err(StoreError::InvalidTransition {
            from: "obsolete",
            to: "sent"
        })
    ));

    Ok(())
}

#[test]
fn machine_state_deserialization_rejects_corrupt_or_inconsistent_json() -> Result<(), Box<dyn Error>>
{
    let base: Value = json!({
        "schema_version": 1,
        "mode": "live",
        "updated_at": "2026-12-15T14:00:00Z",
        "adapters": {},
        "decisions": [],
        "history": []
    });
    assert!(serde_json::from_value::<MachineState>(base.clone()).is_ok());

    let mut wrong_version = base.clone();
    set_json_field(&mut wrong_version, "schema_version", json!(99))?;
    assert!(serde_json::from_value::<MachineState>(wrong_version).is_err());

    let mut unknown_field = base.clone();
    set_json_field(&mut unknown_field, "unexpected", json!(true))?;
    assert!(serde_json::from_value::<MachineState>(unknown_field).is_err());

    let mut adapter_key_mismatch = base.clone();
    set_json_field(
        &mut adapter_key_mismatch,
        "adapters",
        json!({
            "linear": serde_json::to_value(sample_adapter_result("2026-12-15T14:00:00Z")?)?
        }),
    )?;
    assert!(serde_json::from_value::<MachineState>(adapter_key_mismatch).is_err());

    let mut future_decision = base.clone();
    set_json_field(
        &mut future_decision,
        "decisions",
        json!([{
            "id": "dec-future",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "pending",
            "created_at": "2026-12-15T14:10:00Z",
            "updated_at": "2026-12-15T14:10:00Z",
            "last_claim_number": null,
            "transitions": []
        }]),
    )?;
    assert!(serde_json::from_value::<MachineState>(future_decision).is_err());

    let mut obsolete_in_active = base.clone();
    set_json_field(
        &mut obsolete_in_active,
        "updated_at",
        json!("2026-12-15T14:05:00Z"),
    )?;
    set_json_field(
        &mut obsolete_in_active,
        "decisions",
        json!([{
            "id": "dec-1",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "obsolete",
            "created_at": "2026-12-15T14:00:00Z",
            "updated_at": "2026-12-15T14:01:00Z",
            "last_claim_number": null,
            "transitions": [{
                "from": "pending",
                "to": "obsolete",
                "at": "2026-12-15T14:01:00Z",
                "claim_number": null,
                "reason": "PR merged"
            }]
        }]),
    )?;
    assert!(serde_json::from_value::<MachineState>(obsolete_in_active).is_err());

    let mut pending_in_history = base;
    set_json_field(
        &mut pending_in_history,
        "history",
        json!([{
            "id": "dec-2",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "pending",
            "created_at": "2026-12-15T14:00:00Z",
            "updated_at": "2026-12-15T14:00:00Z",
            "last_claim_number": null,
            "transitions": []
        }]),
    )?;
    assert!(serde_json::from_value::<MachineState>(pending_in_history).is_err());

    let record = HandledRecord::new(
        DecisionId::parse("dec-1")?,
        ts("2026-12-15T14:30:00Z")?,
        Some(nz(2)?),
        Some(text("Merged PR")?),
    );
    let parsed: HandledRecord = serde_json::from_str(&serde_json::to_string(&record)?)?;
    assert_eq!(parsed, record);

    Ok(())
}

#[test]
fn adapter_event_memory_rejects_mismatched_forge_scope() -> Result<(), Box<dyn Error>> {
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    state.upsert_adapter(sample_adapter_result("2026-12-15T14:00:00Z")?);
    let mut value = serde_json::to_value(state)?;
    let memory = value
        .get_mut("adapter_memory")
        .and_then(Value::as_object_mut)
        .ok_or("adapter memory")?;
    let mut github = memory.remove("github").ok_or("github memory")?;
    github
        .get_mut("events")
        .and_then(Value::as_object_mut)
        .ok_or("events")?
        .insert(sample_event("foreign-event")?.to_string(), Value::Null);
    memory.insert("linear".into(), github);
    assert!(serde_json::from_value::<MachineState>(value).is_err());
    Ok(())
}

#[test]
fn decision_delivery_channel_and_unverified_direct_submission_persist() -> Result<(), Box<dyn Error>>
{
    use agent_supervisor_store::store::DeliveryChannel;

    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    let direct = DecisionId::parse("dec-direct")?;
    let webhook = DecisionId::parse("dec-webhook")?;
    state.insert_pending_decision(sample_decision("dec-direct", "2026-12-15T14:00:00Z")?)?;
    state.insert_pending_decision(sample_decision("dec-webhook", "2026-12-15T14:00:00Z")?)?;

    state.record_direct_submission(&direct)?;
    let pending_direct = state.active_decision(&direct).ok_or("pending direct")?;
    assert_eq!(
        pending_direct.delivery_channel(),
        Some(DeliveryChannel::Direct)
    );
    assert!(pending_direct.has_unverified_direct_submission());

    let reloaded: MachineState = serde_json::from_str(&serde_json::to_string(&state)?)?;
    assert_eq!(reloaded, state);

    state.mark_decision_sent_via(
        &direct,
        ts("2026-12-15T14:02:00Z")?,
        DeliveryChannel::Direct,
    )?;
    let sent_direct = state.active_decision(&direct).ok_or("sent direct")?;
    assert_eq!(
        sent_direct.delivery_channel(),
        Some(DeliveryChannel::Direct)
    );
    assert!(!sent_direct.has_unverified_direct_submission());

    state.mark_direct_decision_completed(
        &direct,
        ts("2026-12-15T14:04:00Z")?,
        text("Workflow step completed")?,
    )?;
    let done_direct = state.historical_decision(&direct).ok_or("done direct")?;
    assert_eq!(done_direct.status(), DecisionStatus::Handled);
    assert_eq!(
        done_direct.delivery_channel(),
        Some(DeliveryChannel::Direct)
    );
    assert!(!done_direct.has_unverified_direct_submission());

    state.mark_decision_sent_via(
        &webhook,
        ts("2026-12-15T14:02:00Z")?,
        DeliveryChannel::Webhook,
    )?;
    assert_eq!(
        state
            .active_decision(&webhook)
            .and_then(DecisionRecord::delivery_channel),
        Some(DeliveryChannel::Webhook)
    );
    assert!(matches!(
        state.mark_direct_decision_completed(
            &webhook,
            ts("2026-12-15T14:03:00Z")?,
            text("Wrong channel")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));
    state.requeue_decision_pending(&webhook, ts("2026-12-15T14:32:00Z")?, text("Retry")?)?;
    assert!(matches!(
        state.record_direct_submission(&webhook),
        Err(StoreError::InvalidCombination { .. })
    ));
    assert!(matches!(
        state.mark_decision_sent_via(
            &webhook,
            ts("2026-12-15T14:33:00Z")?,
            DeliveryChannel::Direct
        ),
        Err(StoreError::InvalidCombination { .. })
    ));
    state.mark_decision_sent_via(
        &webhook,
        ts("2026-12-15T14:33:00Z")?,
        DeliveryChannel::Webhook,
    )?;

    let reloaded: MachineState = serde_json::from_str(&serde_json::to_string(&state)?)?;
    assert_eq!(reloaded, state);
    Ok(())
}

#[test]
fn decision_delivery_metadata_rejects_invalid_combinations() {
    for invalid_decision in [
        json!({
            "id": "bad-unverified-none",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "pending",
            "created_at": "2026-12-15T14:00:00Z",
            "updated_at": "2026-12-15T14:00:00Z",
            "last_claim_number": null,
            "direct_submission_unverified": true,
            "transitions": []
        }),
        json!({
            "id": "bad-unverified-webhook",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "pending",
            "created_at": "2026-12-15T14:00:00Z",
            "updated_at": "2026-12-15T14:00:00Z",
            "last_claim_number": null,
            "delivery_channel": "webhook",
            "direct_submission_unverified": true,
            "transitions": []
        }),
        json!({
            "id": "bad-unverified-sent",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "sent",
            "created_at": "2026-12-15T14:00:00Z",
            "updated_at": "2026-12-15T14:01:00Z",
            "last_claim_number": null,
            "delivery_channel": "direct",
            "direct_submission_unverified": true,
            "transitions": [{
                "from": "pending",
                "to": "sent",
                "at": "2026-12-15T14:01:00Z",
                "claim_number": null,
                "reason": null
            }]
        }),
        json!({
            "id": "bad-pending-webhook",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "pending",
            "created_at": "2026-12-15T14:00:00Z",
            "updated_at": "2026-12-15T14:00:00Z",
            "last_claim_number": null,
            "delivery_channel": "webhook",
            "transitions": []
        }),
    ] {
        assert!(
            serde_json::from_value::<DecisionRecord>(invalid_decision.clone()).is_err(),
            "expected invalid decision to be rejected: {invalid_decision}"
        );
    }
}
