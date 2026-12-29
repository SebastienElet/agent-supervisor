use std::{fs, path::Path};

use crate::{
    atomic_fs,
    store::{StatePaths, StoreError},
};

use super::{
    super::{database_exists, remove_sqlite_file_set},
    JsonBackupManifest, JsonRollbackReport,
    backup::{ALLOWED_LEGACY_FILES, BACKUP_MANIFEST_FILE, verify_bytes_against_entry},
};

/// Verifies a previously created legacy JSON backup and rolls back the SQLite store by restoring
/// all backed-up JSON files atomically and removing the SQLite WAL database files.
///
/// The backup directory itself is preserved intact so rollback stays auditable and repeatable.
///
/// # Errors
/// Fails closed without modifying the SQLite database if the backup manifest or any backed-up
/// file is missing, mismatched in mode, unexpected in filename, or fails SHA-256 verification.
pub(in crate::store) fn rollback_json_import(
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
