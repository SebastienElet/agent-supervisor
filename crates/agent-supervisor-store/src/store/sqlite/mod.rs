mod auxiliary;
mod commit;
mod journal;
mod migration;
mod pass_commit;
mod read;
mod schema;
mod write;

pub(crate) use auxiliary::{load_blocked_sqlite, load_observations_sqlite};
pub(crate) use commit::{
    StagedSqliteCommit, compact_sqlite_store, save_blocked_sqlite, save_observations_sqlite,
    stage_pass_commit, stage_state_commit,
};
pub(crate) use journal::load_pass_journal_sqlite;
pub use migration::{JsonBackupEntry, JsonBackupManifest, JsonImportReport, JsonRollbackReport};
pub(super) use migration::{import_legacy_json, rollback_json_import};
pub use pass_commit::PassCommit;
pub(crate) use read::load_state_sqlite;
use schema::SQLITE_SCHEMA_VERSION;
pub use schema::SqlitePragmas;
pub(super) use schema::inspect_pragmas;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    atomic_fs,
    store::{RunMode, StoreError},
};

pub(crate) const SQLITE_IMPORT_TEMP_PREFIX: &str = ".state.sqlite3.import.";
const BUSY_TIMEOUT_MS: u64 = 5_000;

pub(super) fn sqlite_err(
    operation: &'static str,
    path: &Path,
    source: &rusqlite::Error,
) -> StoreError {
    StoreError::Sqlite {
        operation,
        path: path.display().to_string(),
        message: source.to_string(),
    }
}

pub(super) fn exec_batch(
    conn: &Connection,
    sql: &str,
    operation: &'static str,
    db_path: &Path,
) -> Result<(), StoreError> {
    conn.execute_batch(sql)
        .map_err(|source| sqlite_err(operation, db_path, &source))
}

pub(super) fn run_in_tx<T>(
    conn: &Connection,
    db_path: &Path,
    begin_op: &'static str,
    commit_op: &'static str,
    body: impl FnOnce(&Connection) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    exec_batch(conn, "BEGIN IMMEDIATE;", begin_op, db_path)?;
    match body(conn) {
        Ok(value) => {
            exec_batch(conn, "COMMIT;", commit_op, db_path)?;
            Ok(value)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

pub(crate) fn database_exists(path: &Path) -> Result<bool, StoreError> {
    path.try_exists()
        .map_err(|source| atomic_fs::io_err("check sqlite store", path, source).into())
}

pub(super) fn wal_sidecar_paths(db_path: &Path) -> [PathBuf; 2] {
    [
        PathBuf::from(format!("{}-wal", db_path.display())),
        PathBuf::from(format!("{}-shm", db_path.display())),
    ]
}

pub(super) fn remove_wal_sidecars(db_path: &Path) -> Result<(), StoreError> {
    for sidecar in wal_sidecar_paths(db_path) {
        atomic_fs::remove_file_if_present(&sidecar)?;
    }
    Ok(())
}

pub(super) fn remove_sqlite_file_set(db_path: &Path) -> Result<(), StoreError> {
    remove_wal_sidecars(db_path)?;
    atomic_fs::remove_file_if_present(db_path)?;
    Ok(())
}

pub(crate) fn open_rw(db_path: &Path) -> Result<Connection, StoreError> {
    if let Some(parent) = db_path.parent() {
        atomic_fs::create_dir_all(parent)?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)
        .map_err(|source| sqlite_err("open sqlite store", db_path, &source))?;
    schema::configure_rw_pragmas(&conn, db_path)?;
    schema::ensure_schema(&conn, db_path)?;
    Ok(conn)
}

pub(crate) fn open_readonly(db_path: &Path) -> Result<Option<Connection>, StoreError> {
    if !database_exists(db_path)? {
        return Ok(None);
    }
    let [wal_path, shm_path] = wal_sidecar_paths(db_path);
    let has_wal_sidecars = database_exists(&wal_path)? || database_exists(&shm_path)?;
    let conn = if has_wal_sidecars {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        Connection::open_with_flags(db_path, flags)
            .map_err(|source| sqlite_err("open sqlite store read-only", db_path, &source))?
    } else {
        let uri = immutable_readonly_uri(db_path);
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        Connection::open_with_flags(&uri, flags)
            .map_err(|source| sqlite_err("open sqlite store read-only", db_path, &source))?
    };
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(|source| sqlite_err("configure read-only busy_timeout", db_path, &source))?;
    exec_batch(
        &conn,
        "PRAGMA query_only = ON;",
        "enable query_only",
        db_path,
    )?;
    schema::verify_readonly_schema(&conn, db_path)?;
    Ok(Some(conn))
}

fn immutable_readonly_uri(db_path: &Path) -> String {
    let raw = db_path.to_string_lossy();
    let mut encoded = String::with_capacity(raw.len().saturating_add(32));
    encoded.push_str("file:");
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            other => encoded.push(other),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    encoded
}

pub(super) fn encode_json<T: Serialize + ?Sized>(
    value: &T,
    db_path: &Path,
) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|source| StoreError::InvalidJson {
        path: db_path.display().to_string(),
        source,
    })
}

pub(super) fn decode_json<T: DeserializeOwned>(raw: &str, db_path: &Path) -> Result<T, StoreError> {
    serde_json::from_str(raw).map_err(|source| StoreError::InvalidJson {
        path: db_path.display().to_string(),
        source,
    })
}

pub(super) fn parse_mode(raw: &str) -> Result<RunMode, StoreError> {
    match raw {
        "live" => Ok(RunMode::Live),
        "dry_run" => Ok(RunMode::DryRun),
        _ => Err(StoreError::InvalidField {
            field: "mode",
            reason: "expected `live` or `dry_run`",
        }),
    }
}

pub(super) fn u64_to_i64(value: u64, field: &'static str) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidField {
        field,
        reason: "integer value exceeds SQLite signed 64-bit range",
    })
}

pub(super) fn usize_to_i64(value: usize, field: &'static str) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::InvalidField {
        field,
        reason: "count exceeds SQLite signed 64-bit range",
    })
}
