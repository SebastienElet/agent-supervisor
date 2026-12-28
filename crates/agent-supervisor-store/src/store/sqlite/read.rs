use std::{collections::BTreeMap, path::Path};

use agent_supervisor_domain::{Timestamp, lifecycle::FencingToken};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::de::DeserializeOwned;

use crate::{
    journal::PassJournalEntry,
    lifecycle::{IntentionOutboxEntry, LifecycleEntry, LifecycleState},
    store::{MachineState, MachineStateInput, RunMode, StoreError},
};

use super::{open_readonly, sqlite_err, write::usize_to_i64};

pub fn load_state_sqlite(
    db_path: &Path,
    expected_mode: RunMode,
) -> Result<Option<MachineState>, StoreError> {
    let Some(conn) = open_readonly(db_path)? else {
        return Ok(None);
    };
    read_machine_state_snapshot(&conn, expected_mode, db_path)
}

pub fn load_blocked_sqlite<T: DeserializeOwned>(
    db_path: &Path,
    expected_mode: RunMode,
) -> Result<Option<T>, StoreError> {
    let Some(conn) = open_readonly(db_path)? else {
        return Ok(None);
    };
    read_blocked_row(&conn, expected_mode, db_path)
}

pub fn load_observations_sqlite<T: DeserializeOwned>(
    db_path: &Path,
) -> Result<Option<T>, StoreError> {
    let Some(conn) = open_readonly(db_path)? else {
        return Ok(None);
    };
    read_observations_row(&conn, db_path)
}

pub fn load_pass_journal_sqlite(
    db_path: &Path,
    limit: Option<usize>,
) -> Result<Vec<PassJournalEntry>, StoreError> {
    let Some(conn) = open_readonly(db_path)? else {
        return Ok(Vec::new());
    };
    read_pass_journal_rows(&conn, db_path, limit)
}

pub(super) fn verify_existing_db_mode(
    conn: &Connection,
    expected_mode: RunMode,
    db_path: &Path,
) -> Result<(), StoreError> {
    if let Some(meta_mode_raw) = conn
        .query_row("SELECT mode FROM store_meta WHERE id = 1;", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map_err(|source| sqlite_err("check store_meta mode", db_path, &source))?
    {
        let found = parse_mode(&meta_mode_raw)?;
        if found != expected_mode {
            return Err(StoreError::ModeMismatch {
                expected: expected_mode,
                found,
            });
        }
    }
    if let Some(blocked_mode_raw) = conn
        .query_row("SELECT mode FROM blocked_state WHERE id = 1;", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map_err(|source| sqlite_err("check blocked_state mode", db_path, &source))?
    {
        let found = parse_mode(&blocked_mode_raw)?;
        if found != expected_mode {
            return Err(StoreError::ModeMismatch {
                expected: expected_mode,
                found,
            });
        }
    }
    Ok(())
}

pub fn read_machine_state_snapshot(
    conn: &Connection,
    expected_mode: RunMode,
    db_path: &Path,
) -> Result<Option<MachineState>, StoreError> {
    conn.execute_batch("BEGIN DEFERRED;")
        .map_err(|source| sqlite_err("begin read snapshot", db_path, &source))?;
    let result = read_machine_state_rows(conn, expected_mode, db_path);
    let _ = conn.execute_batch("COMMIT;");
    result
}

pub fn read_machine_state_rows(
    conn: &Connection,
    expected_mode: RunMode,
    db_path: &Path,
) -> Result<Option<MachineState>, StoreError> {
    let meta = conn
        .query_row(
            "SELECT schema_version, mode, updated_at, last_fencing_token,
                    planning_json, cleanups_json, adapter_memory_json, decisions_json
             FROM store_meta WHERE id = 1;",
            [],
            |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                ))
            },
        )
        .optional()
        .map_err(|source| sqlite_err("query store_meta", db_path, &source))?;

    let Some((
        schema_version,
        mode_raw,
        updated_at_raw,
        last_fencing_raw,
        planning_json,
        cleanups_json,
        adapter_memory_json,
        decisions_json,
    )) = meta
    else {
        return Ok(None);
    };

    let mode = parse_mode(&mode_raw)?;
    if mode != expected_mode {
        return Err(StoreError::ModeMismatch {
            expected: expected_mode,
            found: mode,
        });
    }
    let updated_at = Timestamp::parse(updated_at_raw).map_err(|_| StoreError::InvalidField {
        field: "updated_at",
        reason: "invalid persisted timestamp",
    })?;
    let last_fencing_token = parse_optional_fencing_token(last_fencing_raw)?;
    let history = read_decision_history(conn, db_path)?;
    let items = read_work_item_lifecycles(conn, db_path)?;
    let outbox = read_intention_outbox(conn, db_path)?;

    let input = MachineStateInput {
        planning: decode_json(&planning_json, db_path)?,
        lifecycles: LifecycleState::from_parts(items, outbox, last_fencing_token),
        cleanups: decode_json(&cleanups_json, db_path)?,
        schema_version,
        mode,
        updated_at,
        adapters: BTreeMap::new(),
        adapter_memory: decode_json(&adapter_memory_json, db_path)?,
        decisions: decode_json(&decisions_json, db_path)?,
        history,
    };
    MachineState::new(input).map(Some)
}

fn read_decision_history(
    conn: &Connection,
    db_path: &Path,
) -> Result<Vec<crate::store::DecisionRecord>, StoreError> {
    let mut history = Vec::new();
    let mut stmt = conn
        .prepare("SELECT payload_json FROM decision_history ORDER BY seq ASC;")
        .map_err(|source| sqlite_err("prepare decision_history query", db_path, &source))?;
    let iter = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|source| sqlite_err("query decision_history", db_path, &source))?;
    for row in iter {
        let raw =
            row.map_err(|source| sqlite_err("read decision_history row", db_path, &source))?;
        history.push(decode_json(&raw, db_path)?);
    }
    Ok(history)
}

fn read_work_item_lifecycles(
    conn: &Connection,
    db_path: &Path,
) -> Result<BTreeMap<String, LifecycleEntry>, StoreError> {
    let mut items = BTreeMap::new();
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
    for row in iter {
        let (key, raw) =
            row.map_err(|source| sqlite_err("read work_item_lifecycles row", db_path, &source))?;
        let entry: LifecycleEntry = decode_json(&raw, db_path)?;
        items.insert(key, entry);
    }
    Ok(items)
}

fn read_intention_outbox(
    conn: &Connection,
    db_path: &Path,
) -> Result<Vec<IntentionOutboxEntry>, StoreError> {
    let mut outbox = Vec::new();
    let mut stmt = conn
        .prepare("SELECT payload_json FROM intention_outbox ORDER BY seq ASC;")
        .map_err(|source| sqlite_err("prepare intention_outbox query", db_path, &source))?;
    let iter = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|source| sqlite_err("query intention_outbox", db_path, &source))?;
    for row in iter {
        let raw =
            row.map_err(|source| sqlite_err("read intention_outbox row", db_path, &source))?;
        outbox.push(decode_json(&raw, db_path)?);
    }
    Ok(outbox)
}

pub fn read_blocked_row<T: DeserializeOwned>(
    conn: &Connection,
    expected_mode: RunMode,
    db_path: &Path,
) -> Result<Option<T>, StoreError> {
    let row = conn
        .query_row(
            "SELECT mode, payload_json FROM blocked_state WHERE id = 1;",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|source| sqlite_err("query blocked_state", db_path, &source))?;
    let Some((mode_raw, payload_json)) = row else {
        return Ok(None);
    };
    let mode = parse_mode(&mode_raw)?;
    if mode != expected_mode {
        return Err(StoreError::ModeMismatch {
            expected: expected_mode,
            found: mode,
        });
    }
    decode_json(&payload_json, db_path).map(Some)
}

pub fn read_observations_row<T: DeserializeOwned>(
    conn: &Connection,
    db_path: &Path,
) -> Result<Option<T>, StoreError> {
    let row = conn
        .query_row(
            "SELECT payload_json FROM observations_state WHERE id = 1;",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|source| sqlite_err("query observations_state", db_path, &source))?;
    row.map(|payload_json| decode_json(&payload_json, db_path))
        .transpose()
}

fn read_pass_journal_rows(
    conn: &Connection,
    db_path: &Path,
    limit: Option<usize>,
) -> Result<Vec<PassJournalEntry>, StoreError> {
    let mut entries = Vec::new();
    if let Some(limit_count) = limit {
        let limit_i64 = usize_to_i64(limit_count, "limit")?;
        let mut stmt = conn
            .prepare(
                "SELECT pass_seq, payload_json FROM (
                     SELECT pass_seq, payload_json FROM pass_journal
                     ORDER BY pass_seq DESC LIMIT ?1
                 ) ORDER BY pass_seq ASC;",
            )
            .map_err(|source| sqlite_err("prepare limited pass_journal query", db_path, &source))?;
        let iter = stmt
            .query_map(params![limit_i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|source| sqlite_err("query limited pass_journal", db_path, &source))?;
        for row in iter {
            let (seq, raw) =
                row.map_err(|source| sqlite_err("read pass_journal row", db_path, &source))?;
            entries.push(decode_journal_row(seq, &raw, db_path)?);
        }
    } else {
        let mut stmt = conn
            .prepare("SELECT pass_seq, payload_json FROM pass_journal ORDER BY pass_seq ASC;")
            .map_err(|source| sqlite_err("prepare pass_journal query", db_path, &source))?;
        let iter = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|source| sqlite_err("query pass_journal", db_path, &source))?;
        for row in iter {
            let (seq, raw) =
                row.map_err(|source| sqlite_err("read pass_journal row", db_path, &source))?;
            entries.push(decode_journal_row(seq, &raw, db_path)?);
        }
    }
    Ok(entries)
}

fn decode_journal_row(seq: i64, raw: &str, db_path: &Path) -> Result<PassJournalEntry, StoreError> {
    let mut entry: PassJournalEntry = decode_json(raw, db_path)?;
    let seq_u64 = u64::try_from(seq).map_err(|_| StoreError::InvalidField {
        field: "pass_seq",
        reason: "pass_seq must be non-negative",
    })?;
    entry.pass_seq = Some(seq_u64);
    Ok(entry)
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

fn parse_mode(raw: &str) -> Result<RunMode, StoreError> {
    match raw {
        "live" => Ok(RunMode::Live),
        "dry_run" => Ok(RunMode::DryRun),
        _ => Err(StoreError::InvalidField {
            field: "mode",
            reason: "expected `live` or `dry_run`",
        }),
    }
}

fn decode_json<T: DeserializeOwned>(raw: &str, db_path: &Path) -> Result<T, StoreError> {
    serde_json::from_str(raw).map_err(|source| StoreError::InvalidJson {
        path: db_path.display().to_string(),
        source,
    })
}
