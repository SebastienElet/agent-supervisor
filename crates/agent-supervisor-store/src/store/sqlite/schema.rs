use std::{path::Path, time::Duration};

use rusqlite::{Connection, types::FromSql};

use crate::store::StoreError;

use super::{BUSY_TIMEOUT_MS, database_exists, exec_batch, open_rw, run_in_tx, sqlite_err};

pub(super) const SQLITE_SCHEMA_VERSION: u32 = 1;

const SCHEMA_DDL: &str = "
CREATE TABLE IF NOT EXISTS store_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    schema_version INTEGER NOT NULL,
    mode TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    last_fencing_token INTEGER,
    planning_json TEXT NOT NULL,
    cleanups_json TEXT NOT NULL,
    adapter_memory_json TEXT NOT NULL,
    decisions_json TEXT NOT NULL,
    import_source_json TEXT
);
CREATE TABLE IF NOT EXISTS decision_history (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    decision_id TEXT NOT NULL UNIQUE,
    updated_at TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_decision_history_updated_at
    ON decision_history (updated_at, seq);
CREATE TABLE IF NOT EXISTS work_item_lifecycles (
    work_item_id TEXT PRIMARY KEY,
    updated_at TEXT NOT NULL,
    next_attempt INTEGER NOT NULL,
    is_protected INTEGER NOT NULL,
    is_terminal INTEGER NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS intention_outbox (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    idempotency_key TEXT NOT NULL UNIQUE,
    work_item_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    fencing_token INTEGER NOT NULL,
    in_flight INTEGER NOT NULL,
    cleared INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_intention_outbox_updated_at
    ON intention_outbox (updated_at, seq);
CREATE TABLE IF NOT EXISTS blocked_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    mode TEXT NOT NULL,
    updated_at TEXT,
    payload_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS observations_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    updated_at TEXT,
    payload_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS pass_journal (
    pass_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    pass_id TEXT NOT NULL,
    mode TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    status TEXT NOT NULL,
    state_updated_at TEXT,
    decisions_created INTEGER NOT NULL,
    decisions_obsoleted INTEGER NOT NULL,
    intentions_in_flight INTEGER NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_pass_journal_recorded_at
    ON pass_journal (recorded_at, pass_seq);
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlitePragmas {
    pub journal_mode: String,
    pub synchronous: i64,
    pub foreign_keys: bool,
    pub fullfsync: Option<bool>,
}

fn query_scalar<T: FromSql>(
    conn: &Connection,
    sql: &str,
    operation: &'static str,
    db_path: &Path,
) -> Result<T, StoreError> {
    conn.query_row(sql, [], |row| row.get(0))
        .map_err(|source| sqlite_err(operation, db_path, &source))
}

/// Inspects active durability pragmas on an initialized SQLite store connection.
///
/// # Errors
/// Returns [`StoreError`] if checking, opening, or querying pragmas fails.
pub(in crate::store) fn inspect_pragmas(
    db_path: &Path,
) -> Result<Option<SqlitePragmas>, StoreError> {
    if !database_exists(db_path)? {
        return Ok(None);
    }
    let conn = open_rw(db_path)?;
    let journal_mode: String = query_scalar(
        &conn,
        "PRAGMA journal_mode;",
        "read journal_mode pragma",
        db_path,
    )?;
    let synchronous: i64 = query_scalar(
        &conn,
        "PRAGMA synchronous;",
        "read synchronous pragma",
        db_path,
    )?;
    let foreign_keys: i64 = query_scalar(
        &conn,
        "PRAGMA foreign_keys;",
        "read foreign_keys pragma",
        db_path,
    )?;
    let fullfsync = query_fullfsync(&conn, db_path)?;
    Ok(Some(SqlitePragmas {
        journal_mode,
        synchronous,
        foreign_keys: foreign_keys != 0,
        fullfsync,
    }))
}

#[cfg(target_os = "macos")]
fn query_fullfsync(conn: &Connection, db_path: &Path) -> Result<Option<bool>, StoreError> {
    let val: i64 = query_scalar(conn, "PRAGMA fullfsync;", "read fullfsync pragma", db_path)?;
    Ok(Some(val != 0))
}

#[cfg(not(target_os = "macos"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches macOS signature where PRAGMA fullfsync query is fallible"
)]
const fn query_fullfsync(_conn: &Connection, _db_path: &Path) -> Result<Option<bool>, StoreError> {
    Ok(None)
}

pub(super) fn configure_rw_pragmas(conn: &Connection, db_path: &Path) -> Result<(), StoreError> {
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(|source| sqlite_err("configure busy_timeout", db_path, &source))?;
    let journal_mode: String = query_scalar(
        conn,
        "PRAGMA journal_mode = WAL;",
        "enable WAL journal_mode",
        db_path,
    )?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::Sqlite {
            operation: "verify WAL journal_mode",
            path: db_path.display().to_string(),
            message: format!("expected `wal`, got `{journal_mode}`"),
        });
    }
    exec_batch(
        conn,
        "PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;",
        "configure durability pragmas",
        db_path,
    )?;
    #[cfg(target_os = "macos")]
    {
        exec_batch(
            conn,
            "PRAGMA fullfsync = ON;",
            "enable macOS fullfsync",
            db_path,
        )?;
    }
    Ok(())
}

pub(super) fn ensure_schema(conn: &Connection, db_path: &Path) -> Result<(), StoreError> {
    let current_version: u32 =
        query_scalar(conn, "PRAGMA user_version;", "read user_version", db_path)?;
    if current_version == SQLITE_SCHEMA_VERSION {
        return Ok(());
    }
    if current_version != 0 {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: current_version,
            expected: SQLITE_SCHEMA_VERSION,
        });
    }
    let version_pragma = format!("PRAGMA user_version = {SQLITE_SCHEMA_VERSION};");
    run_in_tx(
        conn,
        db_path,
        "begin schema migration",
        "commit schema migration",
        |tx| {
            exec_batch(tx, SCHEMA_DDL, "initialize sqlite schema", db_path)?;
            exec_batch(tx, &version_pragma, "initialize sqlite schema", db_path)
        },
    )
}

pub(super) fn verify_readonly_schema(conn: &Connection, db_path: &Path) -> Result<(), StoreError> {
    let version: u32 = query_scalar(conn, "PRAGMA user_version;", "read user_version", db_path)?;
    if version != SQLITE_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: version,
            expected: SQLITE_SCHEMA_VERSION,
        });
    }
    let meta_table_exists: i64 = query_scalar(
        conn,
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'store_meta';",
        "verify store_meta table",
        db_path,
    )?;
    if meta_table_exists == 0 {
        return Err(StoreError::Sqlite {
            operation: "verify sqlite schema",
            path: db_path.display().to_string(),
            message: "missing required `store_meta` table".to_owned(),
        });
    }
    Ok(())
}
