use agent_supervisor_domain::{CircuitStatus, ProviderCircuit, SafeErrorClass};

use super::*;

#[test]
fn staged_write_leaves_previous_state_intact_until_commit_and_cleans_up_on_abort()
-> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("staged-write")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let lock = acquire_lock(&store)?;

    let state_v1 = sample_large_state(RunMode::Live, "2026-12-15T14:00:00Z", "v1", 5)?;
    let state_v2 = sample_large_state(RunMode::Live, "2026-12-15T14:05:00Z", "v2", 5)?;
    lock.save_state(&state_v1)?;

    let staged = lock.stage_state(&state_v2)?;
    assert_eq!(staged.database_path(), store.paths().database_file());
    assert!(staged.database_path().exists());
    assert_eq!(store.load_state()?, Some(state_v1.clone()));

    staged.abort()?;
    assert_eq!(store.load_state()?, Some(state_v1));

    let staged_commit = lock.stage_state(&state_v2)?;
    staged_commit.commit()?;
    assert_eq!(store.load_state()?, Some(state_v2));

    lock.release()?;
    Ok(())
}

#[test]
fn provider_circuits_round_trip_atomically_and_reject_corrupt_persisted_state()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("provider-circuits")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let t0 = ts("2026-12-15T14:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let mut circuit = ProviderCircuit::default();
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 1, 300)?;
    state
        .planning_mut()
        .provider_circuits
        .insert("local".to_owned(), circuit.clone());

    save_state_with_lock(&store, &state)?;

    let reloaded = store.load_state()?.ok_or("expected persisted state")?;
    assert_eq!(
        reloaded.planning().provider_circuits.get("local"),
        Some(&circuit)
    );

    let mut corrupt = serde_json::to_value(&reloaded)?;
    corrupt
        .pointer_mut("/planning/provider_circuits/local")
        .ok_or("circuit")?
        .as_object_mut()
        .ok_or("object")?
        .remove("cooldown_until");
    assert!(serde_json::from_value::<MachineState>(corrupt).is_err());

    let mut bad_half_open = serde_json::to_value(&reloaded)?;
    let entry = bad_half_open
        .pointer_mut("/planning/provider_circuits/local")
        .ok_or("circuit")?
        .as_object_mut()
        .ok_or("object")?;
    entry.insert("status".to_owned(), json!(CircuitStatus::HalfOpen));
    assert!(serde_json::from_value::<MachineState>(bad_half_open).is_err());
    Ok(())
}
