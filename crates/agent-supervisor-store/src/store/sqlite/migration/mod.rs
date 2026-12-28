mod backup;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    atomic_fs,
    journal::PassJournalEntry,
    retention::StoreCompactionStats,
    store::{RunMode, StatePaths, StoreError},
};

use super::{
    SQLITE_IMPORT_TEMP_PREFIX, database_exists, open_readonly, open_rw,
    read::{read_blocked_row, read_machine_state_snapshot, read_observations_row},
    sqlite_err,
    write::{
        insert_pass_journal_in_tx, write_blocked_in_tx, write_machine_state_in_tx,
        write_observations_in_tx,
    },
};
use backup::{
    ALLOWED_LEGACY_FILES, BACKUP_MANIFEST_FILE, LegacySourceBundle, create_verified_backup,
    read_and_validate_legacy_files, remove_sqlite_file_set, remove_wal_sidecars,
    verify_bytes_against_entry,
};

static MIGRATION_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JsonBackupEntry {
    pub file_name: String,
    pub byte_len: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JsonBackupManifest {
    pub schema_version: u32,
    pub mode: RunMode,
    pub files: Vec<JsonBackupEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonImportReport {
    pub database_path: PathBuf,
    pub backup_dir: PathBuf,
    pub manifest: JsonBackupManifest,
    pub imported_state: bool,
    pub imported_blocked: bool,
    pub imported_observations: bool,
    pub imported_lifecycle_items: usize,
    pub imported_outbox_entries: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonRollbackReport {
    pub backup_dir: PathBuf,
    pub restored_files: Vec<String>,
    pub removed_database: bool,
}

/// Imports legacy JSON state files into the SQLite WAL store with a verified backup.
///
/// Imports `state.json`, `blocked.json`, and `observations.json` (including embedded lifecycle
/// state), returning `Ok(None)` when the SQLite store already exists or no legacy files exist.
///
/// # Errors
/// Fails closed without creating the SQLite database or modifying legacy files if any legacy JSON
/// file is corrupt, mismatches the store mode, fails backup verification, or fails post-import
/// round-trip verification.
pub fn import_legacy_json(paths: &StatePaths) -> Result<Option<JsonImportReport>, StoreError> {
    if database_exists(paths.database_file())? {
        return Ok(None);
    }
    let bundle = read_and_validate_legacy_files(paths)?;
    if bundle.is_empty() {
        return Ok(None);
    }

    let (backup_dir, manifest) = create_verified_backup(paths, &bundle)?;
    let import_meta = serde_json::json!({
        "backup_dir": backup_dir.display().to_string(),
        "manifest": manifest,
    })
    .to_string();

    let seq = MIGRATION_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_db = paths.state_dir().join(format!(
        "{SQLITE_IMPORT_TEMP_PREFIX}{}.{seq}",
        std::process::id()
    ));
    remove_sqlite_file_set(&temp_db)?;

    if let Err(err) = build_and_install_imported_db(&temp_db, paths, &bundle, &import_meta) {
        let _ = remove_sqlite_file_set(&temp_db);
        return Err(err);
    }

    if bundle.state.is_some() {
        atomic_fs::remove_file_if_present(paths.state_file())?;
    }
    if bundle.blocked.is_some() {
        atomic_fs::remove_file_if_present(&paths.blocked_file())?;
    }
    if bundle.observations.is_some() {
        atomic_fs::remove_file_if_present(&paths.observations_file())?;
    }
    atomic_fs::sync_dir(paths.state_dir())?;

    let (imported_lifecycle_items, imported_outbox_entries) =
        bundle.state.as_ref().map_or((0, 0), |(_, state)| {
            (
                state.lifecycles().items().len(),
                state.lifecycles().outbox().len(),
            )
        });

    Ok(Some(JsonImportReport {
        database_path: paths.database_file().to_path_buf(),
        backup_dir,
        manifest,
        imported_state: bundle.state.is_some(),
        imported_blocked: bundle.blocked.is_some(),
        imported_observations: bundle.observations.is_some(),
        imported_lifecycle_items,
        imported_outbox_entries,
    }))
}

/// Verifies a previously created legacy JSON backup and rolls back the SQLite store by restoring
/// all backed-up JSON files atomically and removing the SQLite WAL database files.
///
/// The backup directory itself is preserved intact so rollback stays auditable and repeatable.
///
/// # Errors
/// Fails closed without modifying the SQLite database if the backup manifest or any backed-up
/// file is missing, mismatched in mode, unexpected in filename, or fails SHA-256 verification.
pub fn rollback_json_import(
    paths: &StatePaths,
    backup_dir: &Path,
) -> Result<JsonRollbackReport, StoreError> {
    let manifest_path = backup_dir.join(BACKUP_MANIFEST_FILE);
    let manifest_bytes = fs::read(&manifest_path)
        .map_err(|source| atomic_fs::io_err("read backup manifest", &manifest_path, source))?;
    let manifest: JsonBackupManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|source| StoreError::InvalidJson {
            path: manifest_path.display().to_string(),
            source,
        })?;
    if manifest.mode != paths.mode() {
        return Err(StoreError::ModeMismatch {
            expected: paths.mode(),
            found: manifest.mode,
        });
    }
    if manifest.files.is_empty() {
        return Err(StoreError::Migration {
            operation: "verify backup manifest",
            path: manifest_path.display().to_string(),
            reason: "backup manifest lists no files".to_owned(),
        });
    }

    let mut verified_files = Vec::with_capacity(manifest.files.len());
    for entry in &manifest.files {
        if !ALLOWED_LEGACY_FILES.contains(&entry.file_name.as_str()) {
            return Err(StoreError::Migration {
                operation: "validate backup entry",
                path: backup_dir.display().to_string(),
                reason: format!("unexpected legacy backup filename `{}`", entry.file_name),
            });
        }
        let source_path = backup_dir.join(&entry.file_name);
        let bytes = fs::read(&source_path)
            .map_err(|source| atomic_fs::io_err("read backup file", &source_path, source))?;
        verify_bytes_against_entry(&bytes, entry, &source_path)?;
        verified_files.push((entry, bytes));
    }

    atomic_fs::create_dir_all(paths.state_dir())?;
    let mut restored_files = Vec::with_capacity(verified_files.len());
    for (entry, bytes) in &verified_files {
        let target = paths.state_dir().join(&entry.file_name);
        atomic_fs::write_atomic(paths.state_dir(), ".rollback.tmp.", &target, bytes)?;
        let restored = fs::read(&target)
            .map_err(|source| atomic_fs::io_err("verify restored json file", &target, source))?;
        verify_bytes_against_entry(&restored, entry, &target)?;
        restored_files.push(entry.file_name.clone());
    }

    let removed_database = database_exists(paths.database_file())?;
    remove_sqlite_file_set(paths.database_file())?;
    atomic_fs::sync_dir(paths.state_dir())?;

    Ok(JsonRollbackReport {
        backup_dir: backup_dir.to_path_buf(),
        restored_files,
        removed_database,
    })
}

fn build_and_install_imported_db(
    temp_db: &Path,
    paths: &StatePaths,
    bundle: &LegacySourceBundle,
    import_meta: &str,
) -> Result<(), StoreError> {
    let conn = open_rw(temp_db)?;
    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|source| sqlite_err("begin legacy json import", temp_db, &source))?;

    let tx_res = (|| -> Result<(), StoreError> {
        if let Some((_, state)) = &bundle.state {
            write_machine_state_in_tx(&conn, state, Some(import_meta), temp_db)?;
        }
        if let Some((_, blocked)) = &bundle.blocked {
            write_blocked_in_tx(&conn, paths.mode(), blocked, temp_db)?;
        }
        if let Some((_, observations)) = &bundle.observations {
            write_observations_in_tx(&conn, observations, temp_db)?;
        }
        let journal_entry = build_import_journal_entry(paths.mode(), bundle)?;
        insert_pass_journal_in_tx(&conn, &journal_entry, temp_db)?;
        Ok(())
    })();

    if let Err(err) = tx_res {
        let _ = conn.execute_batch("ROLLBACK;");
        return Err(err);
    }
    conn.execute_batch("COMMIT;")
        .map_err(|source| sqlite_err("commit legacy json import", temp_db, &source))?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    drop(conn);

    verify_imported_database(temp_db, paths.mode(), bundle)?;
    remove_wal_sidecars(temp_db)?;
    atomic_fs::rename_and_sync_dir(temp_db, paths.database_file())?;
    Ok(())
}

fn build_import_journal_entry(
    mode: RunMode,
    bundle: &LegacySourceBundle,
) -> Result<PassJournalEntry, StoreError> {
    let recorded_at = match bundle
        .state
        .as_ref()
        .map(|(_, s)| s.updated_at().clone())
        .or_else(|| {
            bundle
                .blocked
                .as_ref()
                .and_then(|(_, b)| b.get("updated_at"))
                .and_then(Value::as_str)
                .and_then(|raw| Timestamp::parse(raw).ok())
        }) {
        Some(ts) => ts,
        None => Timestamp::parse("1970-01-01T00:00:00Z").map_err(|_| StoreError::InvalidField {
            field: "recorded_at",
            reason: "fallback epoch timestamp invalid",
        })?,
    };
    let intentions = bundle
        .state
        .as_ref()
        .map(|(_, s)| PassJournalEntry::snapshot_intentions(s.lifecycles()))
        .unwrap_or_default();
    Ok(PassJournalEntry {
        pass_seq: None,
        pass_id: format!("legacy-json-import-{mode}"),
        mode,
        recorded_at,
        status: "legacy_json_import".to_owned(),
        state_updated_at: bundle.state.as_ref().map(|(_, s)| s.updated_at().clone()),
        decisions_created: 0,
        decisions_obsoleted: 0,
        intentions_in_flight: intentions.len(),
        intentions,
        errors: Vec::new(),
        compaction: StoreCompactionStats::default(),
    })
}

fn verify_imported_database(
    db_path: &Path,
    mode: RunMode,
    bundle: &LegacySourceBundle,
) -> Result<(), StoreError> {
    let conn = open_readonly(db_path)?.ok_or_else(|| StoreError::Migration {
        operation: "verify imported database",
        path: db_path.display().to_string(),
        reason: "imported database missing after commit".to_owned(),
    })?;

    let reloaded_state = read_machine_state_snapshot(&conn, mode, db_path)?;
    if reloaded_state.as_ref() != bundle.state.as_ref().map(|(_, s)| s) {
        return Err(StoreError::Migration {
            operation: "verify imported state",
            path: db_path.display().to_string(),
            reason: "imported SQLite MachineState does not match legacy state.json".to_owned(),
        });
    }

    let reloaded_blocked: Option<Value> = read_blocked_row(&conn, mode, db_path)?;
    if reloaded_blocked.as_ref() != bundle.blocked.as_ref().map(|(_, b)| b) {
        return Err(StoreError::Migration {
            operation: "verify imported blocked state",
            path: db_path.display().to_string(),
            reason: "imported SQLite blocked_state does not match legacy blocked.json".to_owned(),
        });
    }

    let reloaded_observations: Option<Value> = read_observations_row(&conn, db_path)?;
    if reloaded_observations.as_ref() != bundle.observations.as_ref().map(|(_, o)| o) {
        return Err(StoreError::Migration {
            operation: "verify imported observations",
            path: db_path.display().to_string(),
            reason: "imported SQLite observations_state does not match legacy observations.json"
                .to_owned(),
        });
    }
    Ok(())
}
