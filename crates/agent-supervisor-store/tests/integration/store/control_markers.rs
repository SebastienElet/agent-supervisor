use agent_supervisor_store::control;

use super::*;

#[test]
fn control_markers_persist_atomically_and_enforce_idempotence() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("control-markers")?;
    let store = StateStore::new(temp.path().join("nested-absent"), RunMode::Live);

    assert!(!control::is_paused(store.paths())?);
    control::set_paused(store.paths(), false)?;
    control::set_paused(store.paths(), true)?;
    assert!(control::is_paused(store.paths())?);
    assert!(store.paths().paused_file().exists());
    control::set_paused(store.paths(), false)?;
    assert!(!control::is_paused(store.paths())?);
    assert!(!store.paths().paused_file().exists());

    let missing_id = DecisionId::parse("missing-dec")?;
    assert!(matches!(
        control::ignore(&store, &missing_id),
        Err(StoreError::DecisionNotFound { .. })
    ));
    assert!(matches!(
        control::relaunch(&store, &missing_id, &ts("2026-12-15T14:00:00Z")?),
        Err(StoreError::DecisionNotFound { .. })
    ));

    let id = DecisionId::parse("dec-ctrl-1")?;
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    state.insert_pending_decision(sample_decision("dec-ctrl-1", "2026-12-15T14:00:00Z")?)?;
    save_state_with_lock(&store, &state)?;

    control::ignore(&store, &id)?;
    control::ignore(&store, &id)?;
    fs::write(store.paths().ignored_dir().join(".request-partial"), b"[")?;
    let ignored_keys = control::ignored(store.paths())?;
    assert!(ignored_keys.contains("github:SebastienElet/agent-supervisor#7"));

    let t_relaunch = ts("2026-12-15T14:05:00Z")?;
    control::relaunch(&store, &id, &t_relaunch)?;
    control::relaunch(&store, &id, &t_relaunch)?;
    assert!(!store.paths().ignored_path(&id).exists());
    assert!(matches!(
        control::relaunch(&store, &id, &ts("2026-12-15T14:05:01Z")?),
        Err(StoreError::InvalidCombination { .. })
    ));

    let applied = control::apply(&mut state, store.paths(), &ts("2026-12-15T14:06:00Z")?)?;
    assert_eq!(applied, vec![id.clone()]);
    assert!(store.paths().relaunch_path(&id).exists());
    control::acknowledge(store.paths(), &applied)?;
    assert!(!store.paths().relaunch_path(&id).exists());
    Ok(())
}
