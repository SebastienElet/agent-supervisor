use super::*;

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
