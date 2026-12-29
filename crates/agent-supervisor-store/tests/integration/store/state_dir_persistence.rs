use agent_supervisor_store::store::{load_blocked_file, load_observations, read_blocked_file};

use super::*;

#[test]
fn observations_and_blocked_persistence_are_atomic_and_fail_closed() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("obs-blocked")?;
    let store = StateStore::new(temp.path(), RunMode::Live);

    assert_eq!(load_observations::<Value>(store.paths())?, None);
    assert_eq!(read_blocked_file::<Value>(store.paths())?, None);
    assert_eq!(load_blocked_file::<Value>(store.paths())?, None);

    let lock = acquire_lock(&store)?;

    let obs = json!({"passes": [], "state_updated_at": "2026-12-15T14:00:00Z"});
    lock.save_observations(&obs)?;
    assert_eq!(store.load_observations::<Value>()?, Some(obs.clone()));
    assert_eq!(load_observations::<Value>(store.paths())?, Some(obs));

    let blocked = json!({"schema_version": 1, "mode": "live", "works": {}});
    assert!(matches!(
        lock.save_blocked_file(RunMode::DryRun, &blocked),
        Err(StoreError::ModeMismatch {
            expected: RunMode::Live,
            found: RunMode::DryRun
        })
    ));
    assert!(!store.paths().blocked_file().exists());

    lock.save_blocked_file(RunMode::Live, &blocked)?;
    assert_eq!(store.read_blocked_file::<Value>()?, Some(blocked.clone()));

    let stale_blocked_tmp = store.paths().state_dir().join(".blocked.json.tmp.99999.0");
    fs::write(&stale_blocked_tmp, b"partial")?;
    assert_eq!(
        read_blocked_file::<Value>(store.paths())?,
        Some(blocked.clone())
    );
    assert!(stale_blocked_tmp.exists());

    assert_eq!(load_blocked_file::<Value>(store.paths())?, Some(blocked));
    assert!(!stale_blocked_tmp.exists());

    fs::write(store.paths().database_file(), b"{corrupt-sqlite")?;
    assert!(matches!(
        load_observations::<Value>(store.paths()),
        Err(StoreError::Sqlite { .. })
    ));
    assert!(matches!(
        read_blocked_file::<Value>(store.paths()),
        Err(StoreError::Sqlite { .. })
    ));

    let legacy_temp = TempTestDir::new("obs-blocked-legacy-corrupt")?;
    let legacy_store = StateStore::new(legacy_temp.path(), RunMode::Live);
    fs::write(legacy_store.paths().observations_file(), b"{corrupt")?;
    assert!(matches!(
        load_observations::<Value>(legacy_store.paths()),
        Err(StoreError::InvalidJson { .. })
    ));
    fs::write(legacy_store.paths().blocked_file(), b"{corrupt")?;
    assert!(matches!(
        read_blocked_file::<Value>(legacy_store.paths()),
        Err(StoreError::InvalidJson { .. })
    ));

    lock.release()?;
    Ok(())
}
