mod commit;
mod migration;
mod read;
mod write;

pub use commit::PassCommit;
pub(crate) use commit::{
    StagedSqliteCommit, compact_sqlite_store, save_blocked_sqlite, save_observations_sqlite,
    stage_pass_commit, stage_state_commit,
};
pub use migration::{
    JsonBackupEntry, JsonBackupManifest, JsonImportReport, JsonRollbackReport, import_legacy_json,
    rollback_json_import,
};
pub(crate) use read::{
    load_blocked_sqlite, load_observations_sqlite, load_pass_journal_sqlite, load_state_sqlite,
};

use std::{path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags};

use crate::{atomic_fs, store::StoreError};

pub const SQLITE_SCHEMA_VERSION: u32 = 1;
pub(crate) const SQLITE_IMPORT_TEMP_PREFIX: &str = ".state.sqlite3.import.";
const BUSY_TIMEOUT_MS: u64 = 5_000;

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

pub(crate) fn database_exists(path: &Path) -> Result<bool, StoreError> {
    path.try_exists()
        .map_err(|source| atomic_fs::io_err("check sqlite store", path, source).into())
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
    configure_rw_pragmas(&conn, db_path)?;
    ensure_schema(&conn, db_path)?;
    Ok(conn)
}

pub(crate) fn open_readonly(db_path: &Path) -> Result<Option<Connection>, StoreError> {
    if !database_exists(db_path)? {
        return Ok(None);
    }
    let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = std::path::PathBuf::from(format!("{}-shm", db_path.display()));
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
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|source| sqlite_err("enable query_only", db_path, &source))?;
    verify_readonly_schema(&conn, db_path)?;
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

/// Inspects active durability pragmas on an initialized SQLite store connection.
///
/// # Errors
/// Returns [`StoreError`] if checking, opening, or querying pragmas fails.
pub fn inspect_pragmas(db_path: &Path) -> Result<Option<SqlitePragmas>, StoreError> {
    if !database_exists(db_path)? {
        return Ok(None);
    }
    let conn = open_rw(db_path)?;
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
        .map_err(|source| sqlite_err("read journal_mode pragma", db_path, &source))?;
    let synchronous: i64 = conn
        .query_row("PRAGMA synchronous;", [], |row| row.get(0))
        .map_err(|source| sqlite_err("read synchronous pragma", db_path, &source))?;
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys;", [], |row| row.get(0))
        .map_err(|source| sqlite_err("read foreign_keys pragma", db_path, &source))?;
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
    let val: i64 = conn
        .query_row("PRAGMA fullfsync;", [], |row| row.get(0))
        .map_err(|source| sqlite_err("read fullfsync pragma", db_path, &source))?;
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

fn configure_rw_pragmas(conn: &Connection, db_path: &Path) -> Result<(), StoreError> {
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(|source| sqlite_err("configure busy_timeout", db_path, &source))?;
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))
        .map_err(|source| sqlite_err("enable WAL journal_mode", db_path, &source))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::Sqlite {
            operation: "verify WAL journal_mode",
            path: db_path.display().to_string(),
            message: format!("expected `wal`, got `{journal_mode}`"),
        });
    }
    conn.execute_batch(
        "PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;",
    )
    .map_err(|source| sqlite_err("configure durability pragmas", db_path, &source))?;
    #[cfg(target_os = "macos")]
    {
        conn.execute_batch("PRAGMA fullfsync = ON;")
            .map_err(|source| sqlite_err("enable macOS fullfsync", db_path, &source))?;
    }
    Ok(())
}

fn ensure_schema(conn: &Connection, db_path: &Path) -> Result<(), StoreError> {
    let current_version: u32 = conn
        .query_row("PRAGMA user_version;", [], |row| row.get(0))
        .map_err(|source| sqlite_err("read user_version", db_path, &source))?;
    if current_version == SQLITE_SCHEMA_VERSION {
        return Ok(());
    }
    if current_version != 0 {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: current_version,
            expected: SQLITE_SCHEMA_VERSION,
        });
    }
    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|source| sqlite_err("begin schema migration", db_path, &source))?;
    let result = conn.execute_batch(SCHEMA_DDL).and_then(|()| {
        conn.execute_batch(&format!("PRAGMA user_version = {SQLITE_SCHEMA_VERSION};"))
    });
    match result {
        Ok(()) => conn
            .execute_batch("COMMIT;")
            .map_err(|source| sqlite_err("commit schema migration", db_path, &source)),
        Err(source) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(sqlite_err("initialize sqlite schema", db_path, &source))
        }
    }
}

fn verify_readonly_schema(conn: &Connection, db_path: &Path) -> Result<(), StoreError> {
    let version: u32 = conn
        .query_row("PRAGMA user_version;", [], |row| row.get(0))
        .map_err(|source| sqlite_err("read user_version", db_path, &source))?;
    if version != SQLITE_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: version,
            expected: SQLITE_SCHEMA_VERSION,
        });
    }
    let meta_table_exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'store_meta';",
            [],
            |row| row.get(0),
        )
        .map_err(|source| sqlite_err("verify store_meta table", db_path, &source))?;
    if meta_table_exists == 0 {
        return Err(StoreError::Sqlite {
            operation: "verify sqlite schema",
            path: db_path.display().to_string(),
            message: "missing required `store_meta` table".to_owned(),
        });
    }
    Ok(())
}
