use std::{error::Error, fs};

use agent_supervisor_store::store::{RunMode, StateStore, StoreError};

use super::{TempDir, acquire_lock, build_state_with_intention};

#[test]
fn corrupt_or_mode_mismatched_legacy_json_fails_closed_without_creating_sqlite()
-> Result<(), Box<dyn Error>> {
    let corrupt_dir = TempDir::new("import-corrupt")?;
    let corrupt_store = StateStore::new(corrupt_dir.path(), RunMode::Live);
    let valid_state =
        build_state_with_intention(RunMode::Live, "2026-12-28T10:00:00Z", "1", "dec-1")?;
    fs::write(
        corrupt_store.paths().state_file(),
        serde_json::to_vec(&valid_state)?,
    )?;
    fs::write(corrupt_store.paths().observations_file(), b"{corrupt-obs")?;

    let lock = acquire_lock(&corrupt_store)?;
    assert!(matches!(
        lock.import_legacy_json(),
        Err(StoreError::InvalidJson { .. })
    ));
    assert!(!corrupt_store.paths().database_file().exists());
    assert!(corrupt_store.paths().state_file().exists());
    assert!(corrupt_store.paths().observations_file().exists());
    lock.release()?;

    let mismatch_dir = TempDir::new("import-mismatch")?;
    let mismatch_store = StateStore::new(mismatch_dir.path(), RunMode::Live);
    let dry_state =
        build_state_with_intention(RunMode::DryRun, "2026-12-28T10:00:00Z", "2", "dec-2")?;
    fs::write(
        mismatch_store.paths().state_file(),
        serde_json::to_vec(&dry_state)?,
    )?;

    let mismatch_lock = acquire_lock(&mismatch_store)?;
    assert!(matches!(
        mismatch_lock.import_legacy_json(),
        Err(StoreError::ModeMismatch {
            expected: RunMode::Live,
            found: RunMode::DryRun
        })
    ));
    assert!(!mismatch_store.paths().database_file().exists());
    assert!(mismatch_store.paths().state_file().exists());
    mismatch_lock.release()?;
    Ok(())
}
