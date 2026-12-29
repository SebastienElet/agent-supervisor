use std::{error::Error, fs};

use agent_supervisor_store::store::{PassCommit, RunMode, StateStore, StoreError};
use serde_json::json;

use super::{
    TempDir, acquire_lock, assert_store_entities, build_state_with_intention, sample_journal_entry,
};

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

    assert_store_entities(&store, &legacy_state, &legacy_blocked, &legacy_obs)?;
    assert!(
        !store.paths().database_file().exists(),
        "read-only access on legacy JSON must not create SQLite database"
    );

    let lock = acquire_lock(&store)?;
    let report = lock
        .import_legacy_json()?
        .ok_or("expected legacy json import report")?;
    assert!(report.imported_state && report.imported_blocked && report.imported_observations);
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

    assert_store_entities(&store, &legacy_state, &legacy_blocked, &legacy_obs)?;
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
    let dry_lock = acquire_lock(&dry_store)?;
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

    assert_store_entities(&store, &legacy_state, &legacy_blocked, &legacy_obs)?;

    let reimport = lock
        .import_legacy_json()?
        .ok_or("expected clean re-import after rollback")?;
    assert_ne!(reimport.backup_dir, report.backup_dir);
    assert_eq!(store.load_state()?, Some(legacy_state));
    lock.release()?;
    Ok(())
}
