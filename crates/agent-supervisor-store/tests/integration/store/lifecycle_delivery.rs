use agent_supervisor_store::store::DeliveryChannel;

use super::*;

#[test]
fn decision_delivery_channel_and_unverified_direct_submission_persist() -> Result<(), Box<dyn Error>>
{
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
