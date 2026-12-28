use std::{error::Error, fs};

use agent_supervisor_store::store::{
    PassCommit, RunLockAcquisition, RunMode, StateStore, StoreError,
};
use serde_json::{Value, json};

use super::{TempDir, build_state_with_intention, sample_journal_entry};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end legacy JSON import, intact SHA-256 backup, tampered-backup rejection, rollback, and re-import"
)]
fn verified_json_import_preserves_intact_backup_and_supports_tested_rollback()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("import-rollback")?;
    let store = StateStore::new(dir.path(), RunMode::Live);

    let legacy_state =
        build_state_with_intention(RunMode::Live, "2026-12-28T10:00:00Z", "351", "dec-351")?;
    let legacy_blocked = json!({
        "schema_version": 1,
        "mode": "live",
        "updated_at": "2026-12-28T10:00:00Z",
        "works": {}
    });
    let legacy_obs = json!({
        "state_updated_at": "2026-12-28T10:00:00Z",
        "passes": [{"outcome": "evaluated"}],
        "queue": [],
        "sources": {}
    });

    let state_bytes = serde_json::to_vec_pretty(&legacy_state)?;
    let blocked_bytes = serde_json::to_vec_pretty(&legacy_blocked)?;
    let obs_bytes = serde_json::to_vec_pretty(&legacy_obs)?;
    fs::write(store.paths().state_file(), &state_bytes)?;
    fs::write(store.paths().blocked_file(), &blocked_bytes)?;
    fs::write(store.paths().observations_file(), &obs_bytes)?;

    assert_eq!(store.load_state()?, Some(legacy_state.clone()));
    assert_eq!(
        store.read_blocked_file::<Value>()?,
        Some(legacy_blocked.clone())
    );
    assert_eq!(
        store.load_observations::<Value>()?,
        Some(legacy_obs.clone())
    );
    assert!(
        !store.paths().database_file().exists(),
        "read-only access on legacy JSON must not create SQLite database"
    );

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock".into());
    };
    let report = lock
        .import_legacy_json()?
        .ok_or("expected legacy json import report")?;
    assert!(report.imported_state);
    assert!(report.imported_blocked);
    assert!(report.imported_observations);
    assert_eq!(report.imported_lifecycle_items, 1);
    assert_eq!(report.imported_outbox_entries, 1);
    assert_eq!(report.manifest.files.len(), 3);
    assert!(store.paths().database_file().exists());
    assert!(!store.paths().state_file().exists());
    assert!(!store.paths().blocked_file().exists());
    assert!(!store.paths().observations_file().exists());

    assert_eq!(fs::read(report.backup_dir.join("state.json"))?, state_bytes);
    assert_eq!(
        fs::read(report.backup_dir.join("blocked.json"))?,
        blocked_bytes
    );
    assert_eq!(
        fs::read(report.backup_dir.join("observations.json"))?,
        obs_bytes
    );
    assert!(report.backup_dir.join("manifest.json").exists());

    assert_eq!(store.load_state()?, Some(legacy_state.clone()));
    assert_eq!(
        store.read_blocked_file::<Value>()?,
        Some(legacy_blocked.clone())
    );
    assert_eq!(
        store.load_observations::<Value>()?,
        Some(legacy_obs.clone())
    );
    let journal = store.load_pass_journal(None)?;
    assert_eq!(journal.len(), 1);
    assert_eq!(
        journal.first().map(|e| e.status.as_str()),
        Some("legacy_json_import")
    );
    assert_eq!(lock.import_legacy_json()?, None);

    let post_import_state =
        build_state_with_intention(RunMode::Live, "2026-12-28T10:05:00Z", "352", "dec-352")?;
    let post_journal = sample_journal_entry(
        "post-import",
        RunMode::Live,
        "2026-12-28T10:05:00Z",
        "evaluated",
        &post_import_state,
    )?;
    let _ = lock.commit_pass(
        PassCommit::new()
            .with_state(&post_import_state)
            .with_journal(post_journal),
    )?;
    assert_eq!(store.load_state()?, Some(post_import_state.clone()));

    let tampered_dir = dir.path().join("tampered-backup");
    fs::create_dir_all(&tampered_dir)?;
    for name in [
        "manifest.json",
        "state.json",
        "blocked.json",
        "observations.json",
    ] {
        fs::copy(report.backup_dir.join(name), tampered_dir.join(name))?;
    }
    fs::write(tampered_dir.join("state.json"), b"{\"tampered\":true}")?;
    assert!(matches!(
        lock.rollback_json_import(&tampered_dir),
        Err(StoreError::Migration { .. })
    ));
    assert!(store.paths().database_file().exists());
    assert_eq!(store.load_state()?, Some(post_import_state));

    let dry_store = StateStore::new(dir.path(), RunMode::DryRun);
    let RunLockAcquisition::Acquired(dry_lock) = dry_store.try_acquire_run_lock()? else {
        return Err("expected dry lock".into());
    };
    assert!(matches!(
        dry_lock.rollback_json_import(&report.backup_dir),
        Err(StoreError::ModeMismatch {
            expected: RunMode::DryRun,
            found: RunMode::Live
        })
    ));
    dry_lock.release()?;

    let rollback = lock.rollback_json_import(&report.backup_dir)?;
    assert!(rollback.removed_database);
    assert_eq!(rollback.restored_files.len(), 3);
    assert!(!store.paths().database_file().exists());
    assert!(!store.paths().wal_file().exists());
    assert!(!store.paths().shm_file().exists());
    assert_eq!(fs::read(store.paths().state_file())?, state_bytes);
    assert_eq!(fs::read(store.paths().blocked_file())?, blocked_bytes);
    assert_eq!(fs::read(store.paths().observations_file())?, obs_bytes);
    assert!(report.backup_dir.join("manifest.json").exists());

    assert_eq!(store.load_state()?, Some(legacy_state.clone()));
    assert_eq!(store.read_blocked_file::<Value>()?, Some(legacy_blocked));
    assert_eq!(store.load_observations::<Value>()?, Some(legacy_obs));

    let reimport = lock
        .import_legacy_json()?
        .ok_or("expected clean re-import after rollback")?;
    assert_ne!(reimport.backup_dir, report.backup_dir);
    assert_eq!(store.load_state()?, Some(legacy_state));
    lock.release()?;
    Ok(())
}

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

    let RunLockAcquisition::Acquired(lock) = corrupt_store.try_acquire_run_lock()? else {
        return Err("expected lock".into());
    };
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

    let RunLockAcquisition::Acquired(mismatch_lock) = mismatch_store.try_acquire_run_lock()? else {
        return Err("expected mismatch lock".into());
    };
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
