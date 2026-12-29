mod backup;
mod rollback;

pub(in crate::store) use rollback::rollback_json_import;

use std::{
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
    SQLITE_IMPORT_TEMP_PREFIX,
    auxiliary::{
        read_blocked_row, read_observations_row, write_blocked_in_tx, write_observations_in_tx,
    },
    database_exists,
    journal::insert_pass_journal_in_tx,
    open_readonly, open_rw,
    read::read_machine_state_snapshot,
    remove_sqlite_file_set, remove_wal_sidecars, run_in_tx,
    write::write_machine_state_in_tx,
};
use backup::{LegacySourceBundle, create_verified_backup, read_and_validate_legacy_files};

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
pub(in crate::store) fn import_legacy_json(
    paths: &StatePaths,
) -> Result<Option<JsonImportReport>, StoreError> {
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

    remove_imported_legacy_files(paths, &bundle)?;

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

fn remove_imported_legacy_files(
    paths: &StatePaths,
    bundle: &LegacySourceBundle,
) -> Result<(), StoreError> {
    let removals = [
        (bundle.state.is_some(), paths.state_file().to_path_buf()),
        (bundle.blocked.is_some(), paths.blocked_file()),
        (bundle.observations.is_some(), paths.observations_file()),
    ];
    for (imported, file_path) in removals {
        if imported {
            atomic_fs::remove_file_if_present(&file_path)?;
        }
    }
    atomic_fs::sync_dir(paths.state_dir())?;
    Ok(())
}

fn build_and_install_imported_db(
    temp_db: &Path,
    paths: &StatePaths,
    bundle: &LegacySourceBundle,
    import_meta: &str,
) -> Result<(), StoreError> {
    let conn = open_rw(temp_db)?;
    run_in_tx(
        &conn,
        temp_db,
        "begin legacy json import",
        "commit legacy json import",
        |tx| {
            if let Some((_, state)) = &bundle.state {
                write_machine_state_in_tx(tx, state, Some(import_meta), temp_db)?;
            }
            if let Some((_, blocked)) = &bundle.blocked {
                write_blocked_in_tx(tx, paths.mode(), blocked, temp_db)?;
            }
            if let Some((_, observations)) = &bundle.observations {
                write_observations_in_tx(tx, observations, temp_db)?;
            }
            let journal_entry = build_import_journal_entry(paths.mode(), bundle)?;
            insert_pass_journal_in_tx(tx, &journal_entry, temp_db)
        },
    )?;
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
    let extracted_ts = bundle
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
        });
    let recorded_at = match extracted_ts {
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
    ensure_match(
        reloaded_state.as_ref() == bundle.state.as_ref().map(|(_, s)| s),
        "verify imported state",
        db_path,
        "imported SQLite MachineState does not match legacy state.json",
    )?;

    let reloaded_blocked: Option<Value> = read_blocked_row(&conn, mode, db_path)?;
    ensure_match(
        reloaded_blocked.as_ref() == bundle.blocked.as_ref().map(|(_, b)| b),
        "verify imported blocked state",
        db_path,
        "imported SQLite blocked_state does not match legacy blocked.json",
    )?;

    let reloaded_observations: Option<Value> = read_observations_row(&conn, db_path)?;
    ensure_match(
        reloaded_observations.as_ref() == bundle.observations.as_ref().map(|(_, o)| o),
        "verify imported observations",
        db_path,
        "imported SQLite observations_state does not match legacy observations.json",
    )
}

fn ensure_match(
    matched: bool,
    operation: &'static str,
    db_path: &Path,
    reason: &str,
) -> Result<(), StoreError> {
    if matched {
        return Ok(());
    }
    Err(StoreError::Migration {
        operation,
        path: db_path.display().to_string(),
        reason: reason.to_owned(),
    })
}
