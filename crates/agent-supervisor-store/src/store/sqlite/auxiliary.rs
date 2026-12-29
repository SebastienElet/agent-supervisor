use std::path::Path;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use serde::de::DeserializeOwned;

use crate::store::{RunMode, StoreError};

use super::{decode_json, encode_json, open_readonly, parse_mode, sqlite_err};

pub(crate) fn load_blocked_sqlite<T: DeserializeOwned>(
    db_path: &Path,
    expected_mode: RunMode,
) -> Result<Option<T>, StoreError> {
    let Some(conn) = open_readonly(db_path)? else {
        return Ok(None);
    };
    read_blocked_row(&conn, expected_mode, db_path)
}

pub(crate) fn load_observations_sqlite<T: DeserializeOwned>(
    db_path: &Path,
) -> Result<Option<T>, StoreError> {
    let Some(conn) = open_readonly(db_path)? else {
        return Ok(None);
    };
    read_observations_row(&conn, db_path)
}

pub(super) fn verify_existing_db_mode(
    conn: &Connection,
    expected_mode: RunMode,
    db_path: &Path,
) -> Result<(), StoreError> {
    const CHECKS: [(&str, &str); 2] = [
        (
            "SELECT mode FROM store_meta WHERE id = 1;",
            "check store_meta mode",
        ),
        (
            "SELECT mode FROM blocked_state WHERE id = 1;",
            "check blocked_state mode",
        ),
    ];
    for (sql, operation) in CHECKS {
        let Some(mode_raw) = conn
            .query_row(sql, [], |row| row.get::<_, String>(0))
            .optional()
            .map_err(|source| sqlite_err(operation, db_path, &source))?
        else {
            continue;
        };
        let found = parse_mode(&mode_raw)?;
        if found != expected_mode {
            return Err(StoreError::ModeMismatch {
                expected: expected_mode,
                found,
            });
        }
    }
    Ok(())
}

pub(super) fn read_blocked_row<T: DeserializeOwned>(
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

pub(super) fn read_observations_row<T: DeserializeOwned>(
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
         VALUES (1, :mode, :updated_at, :payload_json)
         ON CONFLICT(id) DO UPDATE SET
             mode = excluded.mode,
             updated_at = excluded.updated_at,
             payload_json = excluded.payload_json;",
        named_params! {
            ":mode": mode.as_str(),
            ":updated_at": updated_at,
            ":payload_json": payload_json,
        },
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
         VALUES (1, :updated_at, :payload_json)
         ON CONFLICT(id) DO UPDATE SET
             updated_at = excluded.updated_at,
             payload_json = excluded.payload_json;",
        named_params! {
            ":updated_at": updated_at,
            ":payload_json": payload_json,
        },
    )
    .map_err(|source| sqlite_err("upsert observations_state", db_path, &source))?;
    Ok(())
}
