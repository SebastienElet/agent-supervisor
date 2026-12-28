use std::path::Path;

use agent_supervisor_domain::{Timestamp, elapsed_seconds};
use rusqlite::{Connection, params};
use serde::Serialize;

use crate::{
    journal::PassJournalEntry,
    lifecycle::LifecycleState,
    retention::StoreRetentionPolicy,
    store::{MachineState, RunMode, StoreError},
};

use super::sqlite_err;

pub(super) fn write_machine_state_in_tx(
    conn: &Connection,
    state: &MachineState,
    import_source_json: Option<&str>,
    db_path: &Path,
) -> Result<(), StoreError> {
    let planning_json = encode_json(state.planning(), db_path)?;
    let cleanups_json = encode_json(state.cleanups(), db_path)?;
    let adapter_memory_json = encode_json(state.adapter_memory_map(), db_path)?;
    let decisions_json = encode_json(state.decisions(), db_path)?;
    let last_fencing_token = state
        .lifecycles()
        .last_fencing_token()
        .map(|token| u64_to_i64(token.get(), "last_fencing_token"))
        .transpose()?;

    conn.execute(
        "INSERT INTO store_meta (
             id, schema_version, mode, updated_at, last_fencing_token,
             planning_json, cleanups_json, adapter_memory_json, decisions_json, import_source_json
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
             schema_version = excluded.schema_version,
             mode = excluded.mode,
             updated_at = excluded.updated_at,
             last_fencing_token = excluded.last_fencing_token,
             planning_json = excluded.planning_json,
             cleanups_json = excluded.cleanups_json,
             adapter_memory_json = excluded.adapter_memory_json,
             decisions_json = excluded.decisions_json,
             import_source_json = COALESCE(excluded.import_source_json, store_meta.import_source_json);",
        params![
            state.schema_version(),
            state.mode().as_str(),
            state.updated_at().as_str(),
            last_fencing_token,
            planning_json,
            cleanups_json,
            adapter_memory_json,
            decisions_json,
            import_source_json,
        ],
    )
    .map_err(|source| sqlite_err("upsert store_meta", db_path, &source))?;

    replace_decision_history(conn, state, db_path)?;
    replace_work_item_lifecycles(conn, state, db_path)?;
    replace_intention_outbox(conn, state, db_path)?;
    Ok(())
}

fn replace_decision_history(
    conn: &Connection,
    state: &MachineState,
    db_path: &Path,
) -> Result<(), StoreError> {
    conn.execute("DELETE FROM decision_history;", [])
        .map_err(|source| sqlite_err("clear decision_history", db_path, &source))?;
    let mut stmt = conn
        .prepare(
            "INSERT INTO decision_history (decision_id, updated_at, payload_json)
             VALUES (?1, ?2, ?3);",
        )
        .map_err(|source| sqlite_err("prepare decision_history insert", db_path, &source))?;
    for decision in state.history() {
        let payload_json = encode_json(decision, db_path)?;
        stmt.execute(params![
            decision.id().as_str(),
            decision.updated_at().as_str(),
            payload_json
        ])
        .map_err(|source| sqlite_err("insert decision_history", db_path, &source))?;
    }
    Ok(())
}

fn replace_work_item_lifecycles(
    conn: &Connection,
    state: &MachineState,
    db_path: &Path,
) -> Result<(), StoreError> {
    conn.execute("DELETE FROM work_item_lifecycles;", [])
        .map_err(|source| sqlite_err("clear work_item_lifecycles", db_path, &source))?;
    let mut stmt = conn
        .prepare(
            "INSERT INTO work_item_lifecycles (
                 work_item_id, updated_at, next_attempt, is_protected, is_terminal, payload_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6);",
        )
        .map_err(|source| sqlite_err("prepare work_item_lifecycles insert", db_path, &source))?;
    for (key, entry) in state.lifecycles().items() {
        let payload_json = encode_json(entry, db_path)?;
        let next_attempt = u64_to_i64(entry.next_attempt.get(), "next_attempt")?;
        let is_protected = i64::from(LifecycleState::is_entry_protected(entry));
        let is_terminal = i64::from(LifecycleState::is_entry_terminal(entry));
        stmt.execute(params![
            key,
            entry.updated_at.as_str(),
            next_attempt,
            is_protected,
            is_terminal,
            payload_json
        ])
        .map_err(|source| sqlite_err("insert work_item_lifecycles", db_path, &source))?;
    }
    Ok(())
}

fn replace_intention_outbox(
    conn: &Connection,
    state: &MachineState,
    db_path: &Path,
) -> Result<(), StoreError> {
    conn.execute("DELETE FROM intention_outbox;", [])
        .map_err(|source| sqlite_err("clear intention_outbox", db_path, &source))?;
    let mut stmt = conn
        .prepare(
            "INSERT INTO intention_outbox (
                 idempotency_key, work_item_id, kind, fencing_token,
                 in_flight, cleared, created_at, updated_at, payload_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9);",
        )
        .map_err(|source| sqlite_err("prepare intention_outbox insert", db_path, &source))?;
    for entry in state.lifecycles().outbox() {
        let payload_json = encode_json(entry, db_path)?;
        let kind_json = encode_json(&entry.kind, db_path)?;
        let token = u64_to_i64(entry.fencing_token.get(), "fencing_token")?;
        stmt.execute(params![
            entry.idempotency_key.to_string(),
            entry.work_item_id.to_string(),
            kind_json,
            token,
            i64::from(entry.is_in_flight()),
            i64::from(entry.cleared),
            entry.created_at.as_str(),
            entry.updated_at.as_str(),
            payload_json
        ])
        .map_err(|source| sqlite_err("insert intention_outbox", db_path, &source))?;
    }
    Ok(())
}

pub(super) fn write_blocked_in_tx(
    conn: &Connection,
    mode: RunMode,
    value: &serde_json::Value,
    db_path: &Path,
) -> Result<(), StoreError> {
    let payload_json = encode_json(value, db_path)?;
    let updated_at = value.get("updated_at").and_then(serde_json::Value::as_str);
    conn.execute(
        "INSERT INTO blocked_state (id, mode, updated_at, payload_json)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET
             mode = excluded.mode,
             updated_at = excluded.updated_at,
             payload_json = excluded.payload_json;",
        params![mode.as_str(), updated_at, payload_json],
    )
    .map_err(|source| sqlite_err("upsert blocked_state", db_path, &source))?;
    Ok(())
}

pub(super) fn write_observations_in_tx(
    conn: &Connection,
    value: &serde_json::Value,
    db_path: &Path,
) -> Result<(), StoreError> {
    let payload_json = encode_json(value, db_path)?;
    let updated_at = value
        .get("state_updated_at")
        .and_then(serde_json::Value::as_str);
    conn.execute(
        "INSERT INTO observations_state (id, updated_at, payload_json)
         VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET
             updated_at = excluded.updated_at,
             payload_json = excluded.payload_json;",
        params![updated_at, payload_json],
    )
    .map_err(|source| sqlite_err("upsert observations_state", db_path, &source))?;
    Ok(())
}

pub(super) fn insert_pass_journal_in_tx(
    conn: &Connection,
    entry: &PassJournalEntry,
    db_path: &Path,
) -> Result<(), StoreError> {
    let payload_json = encode_json(entry, db_path)?;
    let created = usize_to_i64(entry.decisions_created, "decisions_created")?;
    let obsoleted = usize_to_i64(entry.decisions_obsoleted, "decisions_obsoleted")?;
    let in_flight = usize_to_i64(entry.intentions_in_flight, "intentions_in_flight")?;
    conn.execute(
        "INSERT INTO pass_journal (
             pass_id, mode, recorded_at, status, state_updated_at,
             decisions_created, decisions_obsoleted, intentions_in_flight, payload_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9);",
        params![
            entry.pass_id,
            entry.mode.as_str(),
            entry.recorded_at.as_str(),
            entry.status,
            entry.state_updated_at.as_ref().map(Timestamp::as_str),
            created,
            obsoleted,
            in_flight,
            payload_json,
        ],
    )
    .map_err(|source| sqlite_err("insert pass_journal", db_path, &source))?;
    Ok(())
}

pub(super) fn compact_pass_journal_in_tx(
    conn: &Connection,
    now: &Timestamp,
    policy: &StoreRetentionPolicy,
    db_path: &Path,
) -> Result<usize, StoreError> {
    let mut rows = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT pass_seq, recorded_at FROM pass_journal ORDER BY pass_seq ASC;")
            .map_err(|source| sqlite_err("query pass_journal for compaction", db_path, &source))?;
        let iter = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|source| sqlite_err("read pass_journal compaction rows", db_path, &source))?;
        for item in iter {
            rows.push(item.map_err(|source| {
                sqlite_err("decode pass_journal compaction row", db_path, &source)
            })?);
        }
    }

    let mut to_delete = Vec::new();
    let mut remaining = Vec::with_capacity(rows.len());
    for (seq, recorded_at) in rows {
        let expired = Timestamp::parse(&recorded_at).is_ok_and(|ts| {
            elapsed_seconds(&ts, now).is_some_and(|age| age >= policy.pass_journal_retention_secs)
        });
        if expired {
            to_delete.push(seq);
        } else {
            remaining.push(seq);
        }
    }

    if remaining.len() > policy.max_pass_journal_entries {
        let excess = remaining
            .len()
            .saturating_sub(policy.max_pass_journal_entries);
        to_delete.extend(remaining.into_iter().take(excess));
    }

    let mut evicted = 0usize;
    if !to_delete.is_empty() {
        let mut stmt = conn
            .prepare("DELETE FROM pass_journal WHERE pass_seq = ?1;")
            .map_err(|source| sqlite_err("prepare pass_journal delete", db_path, &source))?;
        for seq in to_delete {
            let deleted = stmt.execute(params![seq]).map_err(|source| {
                sqlite_err("delete expired pass_journal row", db_path, &source)
            })?;
            evicted = evicted.saturating_add(deleted);
        }
    }
    Ok(evicted)
}

fn encode_json<T: Serialize + ?Sized>(value: &T, db_path: &Path) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|source| StoreError::InvalidJson {
        path: db_path.display().to_string(),
        source,
    })
}

fn u64_to_i64(value: u64, field: &'static str) -> Result<i64, StoreError> {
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
