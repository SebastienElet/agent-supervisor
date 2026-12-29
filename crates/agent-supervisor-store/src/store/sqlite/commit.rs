use std::path::{Path, PathBuf};

use agent_supervisor_domain::Timestamp;
use rusqlite::Connection;
use serde::Serialize;

use crate::{
    retention::{StoreCompactionStats, StoreRetentionPolicy},
    store::{MachineState, RunMode, StoreError},
};

use super::{
    PassCommit,
    auxiliary::{verify_existing_db_mode, write_blocked_in_tx, write_observations_in_tx},
    exec_batch,
    journal::{compact_pass_journal_in_tx, insert_pass_journal_in_tx},
    open_rw,
    read::read_machine_state_rows,
    run_in_tx,
    write::write_machine_state_in_tx,
};

#[derive(Debug)]
pub struct StagedSqliteCommit {
    conn: Connection,
    db_path: PathBuf,
    stats: StoreCompactionStats,
    finished: bool,
}

impl StagedSqliteCommit {
    #[must_use]
    pub fn database_path(&self) -> &Path {
        &self.db_path
    }

    #[must_use]
    pub const fn stats(&self) -> StoreCompactionStats {
        self.stats
    }

    /// Commits the staged SQLite transaction durably.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] if `COMMIT` fails.
    pub fn commit(mut self) -> Result<StoreCompactionStats, StoreError> {
        self.finished = true;
        exec_batch(
            &self.conn,
            "COMMIT;",
            "commit sqlite transaction",
            &self.db_path,
        )?;
        Ok(self.stats)
    }

    /// Aborts and rolls back the staged SQLite transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] if `ROLLBACK` fails.
    pub fn abort(mut self) -> Result<(), StoreError> {
        self.finished = true;
        exec_batch(
            &self.conn,
            "ROLLBACK;",
            "rollback sqlite transaction",
            &self.db_path,
        )
    }
}

impl Drop for StagedSqliteCommit {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.conn.execute_batch("ROLLBACK;");
        }
    }
}

pub fn stage_state_commit(
    db_path: &Path,
    expected_mode: RunMode,
    state: &MachineState,
) -> Result<StagedSqliteCommit, StoreError> {
    stage_pass_commit(db_path, expected_mode, PassCommit::new().with_state(state))
}

pub fn save_blocked_sqlite<T: Serialize>(
    db_path: &Path,
    expected_mode: RunMode,
    mode: RunMode,
    value: &T,
) -> Result<(), StoreError> {
    let commit = PassCommit::new().with_blocked(mode, value)?;
    let _ = commit_pass(db_path, expected_mode, commit)?;
    Ok(())
}

pub fn save_observations_sqlite<T: Serialize>(
    db_path: &Path,
    expected_mode: RunMode,
    value: &T,
) -> Result<(), StoreError> {
    let commit = PassCommit::new().with_observations(value)?;
    let _ = commit_pass(db_path, expected_mode, commit)?;
    Ok(())
}

pub fn commit_pass(
    db_path: &Path,
    expected_mode: RunMode,
    commit: PassCommit<'_>,
) -> Result<StoreCompactionStats, StoreError> {
    stage_pass_commit(db_path, expected_mode, commit)?.commit()
}

pub fn stage_pass_commit(
    db_path: &Path,
    expected_mode: RunMode,
    commit: PassCommit<'_>,
) -> Result<StagedSqliteCommit, StoreError> {
    commit.validate_modes(expected_mode)?;
    let effective_now = commit.effective_now();
    let (compacted_state, mut summary) = commit.prepare_compacted_state(effective_now.as_ref());
    let state_to_write = compacted_state.as_ref().or(commit.state);

    let conn = open_rw(db_path)?;
    exec_batch(
        &conn,
        "BEGIN IMMEDIATE;",
        "begin sqlite transaction",
        db_path,
    )?;

    if let Err(err) = write_pass_in_tx(
        &conn,
        db_path,
        expected_mode,
        state_to_write,
        commit,
        effective_now.as_ref(),
        &mut summary,
    ) {
        let _ = conn.execute_batch("ROLLBACK;");
        return Err(err);
    }

    Ok(StagedSqliteCommit {
        conn,
        db_path: db_path.to_path_buf(),
        stats: summary,
        finished: false,
    })
}

fn write_pass_in_tx(
    conn: &Connection,
    db_path: &Path,
    expected_mode: RunMode,
    state_to_write: Option<&MachineState>,
    commit: PassCommit<'_>,
    effective_now: Option<&Timestamp>,
    summary: &mut StoreCompactionStats,
) -> Result<(), StoreError> {
    verify_existing_db_mode(conn, expected_mode, db_path)?;
    if let Some(state) = state_to_write {
        write_machine_state_in_tx(conn, state, None, db_path)?;
    }
    if let Some((mode, blocked)) = &commit.blocked {
        write_blocked_in_tx(conn, *mode, blocked, db_path)?;
    }
    if let Some(observations) = &commit.observations {
        write_observations_in_tx(conn, observations, db_path)?;
    }
    if let Some(mut entry) = commit.journal_entry {
        if entry.compaction.total_evicted() == 0 && summary.total_evicted() > 0 {
            entry.compaction = *summary;
        }
        insert_pass_journal_in_tx(conn, &entry, db_path)?;
    }
    if let (Some(policy), Some(now)) = (commit.retention, effective_now) {
        summary.pass_journal_entries_evicted =
            compact_pass_journal_in_tx(conn, now, &policy, db_path)?;
    }
    Ok(())
}

pub fn compact_sqlite_store(
    db_path: &Path,
    expected_mode: RunMode,
    now: &Timestamp,
    policy: &StoreRetentionPolicy,
) -> Result<StoreCompactionStats, StoreError> {
    let conn = open_rw(db_path)?;
    run_in_tx(
        &conn,
        db_path,
        "begin compaction transaction",
        "commit compaction transaction",
        |tx| {
            verify_existing_db_mode(tx, expected_mode, db_path)?;
            let mut summary = StoreCompactionStats::default();
            if let Some(mut state) = read_machine_state_rows(tx, expected_mode, db_path)? {
                summary = state.compact(now, policy);
                write_machine_state_in_tx(tx, &state, None, db_path)?;
            }
            summary.pass_journal_entries_evicted =
                compact_pass_journal_in_tx(tx, now, policy, db_path)?;
            Ok(summary)
        },
    )
}
