use std::{collections::BTreeMap, path::Path};

use agent_supervisor_domain::{Timestamp, lifecycle::FencingToken};
use rusqlite::{Connection, OptionalExtension as _};
use serde::de::DeserializeOwned;

use crate::{
    lifecycle::{IntentionOutboxEntry, LifecycleEntry, LifecycleState},
    store::{DecisionRecord, MachineState, RunMode, StoreError, machine::MachineStateInput},
};

use super::{decode_json, exec_batch, open_readonly, parse_mode, sqlite_err};

pub(crate) fn load_state_sqlite(
    db_path: &Path,
    expected_mode: RunMode,
) -> Result<Option<MachineState>, StoreError> {
    let Some(conn) = open_readonly(db_path)? else {
        return Ok(None);
    };
    read_machine_state_snapshot(&conn, expected_mode, db_path)
}

pub(super) fn read_machine_state_snapshot(
    conn: &Connection,
    expected_mode: RunMode,
    db_path: &Path,
) -> Result<Option<MachineState>, StoreError> {
    exec_batch(conn, "BEGIN DEFERRED;", "begin read snapshot", db_path)?;
    let result = read_machine_state_rows(conn, expected_mode, db_path);
    let _ = conn.execute_batch("COMMIT;");
    result
}

pub(super) fn read_machine_state_rows(
    conn: &Connection,
    expected_mode: RunMode,
    db_path: &Path,
) -> Result<Option<MachineState>, StoreError> {
    let Some(meta) = query_store_meta(conn, db_path)? else {
        return Ok(None);
    };

    let mode = parse_mode(&meta.mode_raw)?;
    if mode != expected_mode {
        return Err(StoreError::ModeMismatch {
            expected: expected_mode,
            found: mode,
        });
    }
    let updated_at =
        Timestamp::parse(meta.updated_at_raw).map_err(|_| StoreError::InvalidField {
            field: "updated_at",
            reason: "invalid persisted timestamp",
        })?;
    let last_fencing_token = parse_optional_fencing_token(meta.last_fencing_raw)?;
    let history: Vec<DecisionRecord> = read_json_rows(
        conn,
        "SELECT payload_json FROM decision_history ORDER BY seq ASC;",
        "decision_history",
        db_path,
    )?;
    let items = read_work_item_lifecycles(conn, db_path)?;
    let outbox: Vec<IntentionOutboxEntry> = read_json_rows(
        conn,
        "SELECT payload_json FROM intention_outbox ORDER BY seq ASC;",
        "intention_outbox",
        db_path,
    )?;

    let input = MachineStateInput {
        planning: decode_json(&meta.planning_json, db_path)?,
        lifecycles: LifecycleState::from_parts(items, outbox, last_fencing_token),
        cleanups: decode_json(&meta.cleanups_json, db_path)?,
        schema_version: meta.schema_version,
        mode,
        updated_at,
        adapters: BTreeMap::new(),
        adapter_memory: decode_json(&meta.adapter_memory_json, db_path)?,
        decisions: decode_json(&meta.decisions_json, db_path)?,
        history,
    };
    MachineState::new(input).map(Some)
}

struct StoreMetaRow {
    schema_version: u32,
    mode_raw: String,
    updated_at_raw: String,
    last_fencing_raw: Option<i64>,
    planning_json: String,
    cleanups_json: String,
    adapter_memory_json: String,
    decisions_json: String,
}

fn query_store_meta(conn: &Connection, db_path: &Path) -> Result<Option<StoreMetaRow>, StoreError> {
    conn.query_row(
        "SELECT schema_version, mode, updated_at, last_fencing_token,
                planning_json, cleanups_json, adapter_memory_json, decisions_json
         FROM store_meta WHERE id = 1;",
        [],
        |row| {
            Ok(StoreMetaRow {
                schema_version: row.get(0)?,
                mode_raw: row.get(1)?,
                updated_at_raw: row.get(2)?,
                last_fencing_raw: row.get(3)?,
                planning_json: row.get(4)?,
                cleanups_json: row.get(5)?,
                adapter_memory_json: row.get(6)?,
                decisions_json: row.get(7)?,
            })
        },
    )
    .optional()
    .map_err(|source| sqlite_err("query store_meta", db_path, &source))
}

fn read_json_rows<T: DeserializeOwned>(
    conn: &Connection,
    sql: &str,
    operation: &'static str,
    db_path: &Path,
) -> Result<Vec<T>, StoreError> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|source| sqlite_err(operation, db_path, &source))?;
    let iter = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|source| sqlite_err(operation, db_path, &source))?;
    let mut items = Vec::new();
    for row in iter {
        let raw = row.map_err(|source| sqlite_err(operation, db_path, &source))?;
        items.push(decode_json(&raw, db_path)?);
    }
    Ok(items)
}

fn read_work_item_lifecycles(
    conn: &Connection,
    db_path: &Path,
) -> Result<BTreeMap<String, LifecycleEntry>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT work_item_id, payload_json
             FROM work_item_lifecycles ORDER BY work_item_id ASC;",
        )
        .map_err(|source| sqlite_err("prepare work_item_lifecycles query", db_path, &source))?;
    let iter = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|source| sqlite_err("query work_item_lifecycles", db_path, &source))?;
    let mut items = BTreeMap::new();
    for row in iter {
        let (key, raw) =
            row.map_err(|source| sqlite_err("read work_item_lifecycles row", db_path, &source))?;
        items.insert(key, decode_json(&raw, db_path)?);
    }
    Ok(items)
}

fn parse_optional_fencing_token(raw: Option<i64>) -> Result<Option<FencingToken>, StoreError> {
    raw.map(|val| {
        let unsigned = u64::try_from(val).map_err(|_| StoreError::InvalidField {
            field: "last_fencing_token",
            reason: "fencing token must be positive",
        })?;
        FencingToken::new(unsigned).map_err(|_| StoreError::InvalidField {
            field: "last_fencing_token",
            reason: "fencing token must be non-zero",
        })
    })
    .transpose()
}
