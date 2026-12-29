use std::path::Path;

use agent_supervisor_domain::{Timestamp, elapsed_seconds};
use rusqlite::{Connection, named_params};

use crate::{journal::PassJournalEntry, retention::StoreRetentionPolicy, store::StoreError};

use super::{decode_json, encode_json, open_readonly, sqlite_err, usize_to_i64};

pub(crate) fn load_pass_journal_sqlite(
    db_path: &Path,
    limit: Option<usize>,
) -> Result<Vec<PassJournalEntry>, StoreError> {
    let Some(conn) = open_readonly(db_path)? else {
        return Ok(Vec::new());
    };
    read_pass_journal_rows(&conn, db_path, limit)
}

fn read_pass_journal_rows(
    conn: &Connection,
    db_path: &Path,
    limit: Option<usize>,
) -> Result<Vec<PassJournalEntry>, StoreError> {
    let limit_i64 = limit
        .map(|count| usize_to_i64(count, "limit"))
        .transpose()?
        .unwrap_or(-1);
    let mut stmt = conn
        .prepare(
            "SELECT pass_seq, payload_json FROM (
                 SELECT pass_seq, payload_json FROM pass_journal
                 ORDER BY pass_seq DESC LIMIT :limit
             ) ORDER BY pass_seq ASC;",
        )
        .map_err(|source| sqlite_err("prepare pass_journal query", db_path, &source))?;
    let iter = stmt
        .query_map(named_params! { ":limit": limit_i64 }, |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|source| sqlite_err("query pass_journal", db_path, &source))?;
    let mut entries = Vec::new();
    for row in iter {
        let (seq, raw) =
            row.map_err(|source| sqlite_err("read pass_journal row", db_path, &source))?;
        entries.push(decode_journal_row(seq, &raw, db_path)?);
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
         ) VALUES (
             :pass_id, :mode, :recorded_at, :status, :state_updated_at,
             :decisions_created, :decisions_obsoleted, :intentions_in_flight, :payload_json
         );",
        named_params! {
            ":pass_id": entry.pass_id,
            ":mode": entry.mode.as_str(),
            ":recorded_at": entry.recorded_at.as_str(),
            ":status": entry.status,
            ":state_updated_at": entry.state_updated_at.as_ref().map(Timestamp::as_str),
            ":decisions_created": created,
            ":decisions_obsoleted": obsoleted,
            ":intentions_in_flight": in_flight,
            ":payload_json": payload_json,
        },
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
    let rows = load_compaction_candidates(conn, db_path)?;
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

    if to_delete.is_empty() {
        return Ok(0);
    }
    let mut evicted = 0usize;
    let mut stmt = conn
        .prepare("DELETE FROM pass_journal WHERE pass_seq = :seq;")
        .map_err(|source| sqlite_err("prepare pass_journal delete", db_path, &source))?;
    for seq in to_delete {
        let deleted = stmt
            .execute(named_params! { ":seq": seq })
            .map_err(|source| sqlite_err("delete expired pass_journal row", db_path, &source))?;
        evicted = evicted.saturating_add(deleted);
    }
    Ok(evicted)
}

fn load_compaction_candidates(
    conn: &Connection,
    db_path: &Path,
) -> Result<Vec<(i64, String)>, StoreError> {
    let mut stmt = conn
        .prepare("SELECT pass_seq, recorded_at FROM pass_journal ORDER BY pass_seq ASC;")
        .map_err(|source| sqlite_err("query pass_journal for compaction", db_path, &source))?;
    let iter = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|source| sqlite_err("read pass_journal compaction rows", db_path, &source))?;
    iter.collect::<Result<Vec<_>, _>>()
        .map_err(|source| sqlite_err("decode pass_journal compaction row", db_path, &source))
}
