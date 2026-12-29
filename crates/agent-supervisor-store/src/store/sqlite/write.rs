use std::path::Path;

use rusqlite::{Connection, named_params};

use crate::{
    lifecycle::LifecycleState,
    store::{MachineState, StoreError},
};

use super::{encode_json, sqlite_err, u64_to_i64};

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
         ) VALUES (
             1, :schema_version, :mode, :updated_at, :last_fencing_token,
             :planning_json, :cleanups_json, :adapter_memory_json, :decisions_json,
             :import_source_json
         )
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
        named_params! {
            ":schema_version": state.schema_version(),
            ":mode": state.mode().as_str(),
            ":updated_at": state.updated_at().as_str(),
            ":last_fencing_token": last_fencing_token,
            ":planning_json": planning_json,
            ":cleanups_json": cleanups_json,
            ":adapter_memory_json": adapter_memory_json,
            ":decisions_json": decisions_json,
            ":import_source_json": import_source_json,
        },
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
             VALUES (:decision_id, :updated_at, :payload_json);",
        )
        .map_err(|source| sqlite_err("prepare decision_history insert", db_path, &source))?;
    for decision in state.history() {
        let payload_json = encode_json(decision, db_path)?;
        stmt.execute(named_params! {
            ":decision_id": decision.id().as_str(),
            ":updated_at": decision.updated_at().as_str(),
            ":payload_json": payload_json,
        })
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
             ) VALUES (
                 :work_item_id, :updated_at, :next_attempt,
                 :is_protected, :is_terminal, :payload_json
             );",
        )
        .map_err(|source| sqlite_err("prepare work_item_lifecycles insert", db_path, &source))?;
    for (key, entry) in state.lifecycles().items() {
        let payload_json = encode_json(entry, db_path)?;
        let next_attempt = u64_to_i64(entry.next_attempt.get(), "next_attempt")?;
        stmt.execute(named_params! {
            ":work_item_id": key,
            ":updated_at": entry.updated_at.as_str(),
            ":next_attempt": next_attempt,
            ":is_protected": i64::from(LifecycleState::is_entry_protected(entry)),
            ":is_terminal": i64::from(LifecycleState::is_entry_terminal(entry)),
            ":payload_json": payload_json,
        })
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
             ) VALUES (
                 :idempotency_key, :work_item_id, :kind, :fencing_token,
                 :in_flight, :cleared, :created_at, :updated_at, :payload_json
             );",
        )
        .map_err(|source| sqlite_err("prepare intention_outbox insert", db_path, &source))?;
    for entry in state.lifecycles().outbox() {
        let payload_json = encode_json(entry, db_path)?;
        let kind_json = encode_json(&entry.kind, db_path)?;
        let token = u64_to_i64(entry.fencing_token.get(), "fencing_token")?;
        stmt.execute(named_params! {
            ":idempotency_key": entry.idempotency_key.to_string(),
            ":work_item_id": entry.work_item_id.to_string(),
            ":kind": kind_json,
            ":fencing_token": token,
            ":in_flight": i64::from(entry.is_in_flight()),
            ":cleared": i64::from(entry.cleared),
            ":created_at": entry.created_at.as_str(),
            ":updated_at": entry.updated_at.as_str(),
            ":payload_json": payload_json,
        })
        .map_err(|source| sqlite_err("insert intention_outbox", db_path, &source))?;
    }
    Ok(())
}
