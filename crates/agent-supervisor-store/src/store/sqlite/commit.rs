use std::path::{Path, PathBuf};

use agent_supervisor_domain::Timestamp;
use rusqlite::Connection;
use serde::Serialize;

use crate::{
    journal::PassJournalEntry,
    retention::{StoreCompactionStats, StoreRetentionPolicy},
    store::{MachineState, RunMode, StoreError},
};

use super::{
    open_rw,
    read::{read_machine_state_rows, verify_existing_db_mode},
    sqlite_err,
    write::{
        compact_pass_journal_in_tx, insert_pass_journal_in_tx, write_blocked_in_tx,
        write_machine_state_in_tx, write_observations_in_tx,
    },
};

#[derive(Debug, Default)]
pub struct PassCommit<'a> {
    pub state: Option<&'a MachineState>,
    pub blocked: Option<(RunMode, serde_json::Value)>,
    pub observations: Option<serde_json::Value>,
    pub journal_entry: Option<PassJournalEntry>,
    pub retention: Option<StoreRetentionPolicy>,
    pub now: Option<Timestamp>,
}

impl<'a> PassCommit<'a> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn with_state(mut self, state: &'a MachineState) -> Self {
        self.state = Some(state);
        self
    }

    /// Attaches a mode-tagged blocked-tracker payload to this atomic pass commit.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidJson`] if serialization fails.
    pub fn with_blocked(
        mut self,
        mode: RunMode,
        value: &impl Serialize,
    ) -> Result<Self, StoreError> {
        let encoded = serde_json::to_value(value).map_err(|source| StoreError::InvalidJson {
            path: "blocked_state".to_owned(),
            source,
        })?;
        self.blocked = Some((mode, encoded));
        Ok(self)
    }

    /// Attaches an observations payload to this atomic pass commit.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidJson`] if serialization fails.
    pub fn with_observations(mut self, value: &impl Serialize) -> Result<Self, StoreError> {
        let encoded = serde_json::to_value(value).map_err(|source| StoreError::InvalidJson {
            path: "observations_state".to_owned(),
            source,
        })?;
        self.observations = Some(encoded);
        Ok(self)
    }

    #[must_use]
    pub fn with_journal(mut self, entry: PassJournalEntry) -> Self {
        self.journal_entry = Some(entry);
        self
    }

    #[must_use]
    pub const fn with_retention(mut self, policy: StoreRetentionPolicy) -> Self {
        self.retention = Some(policy);
        self
    }

    #[must_use]
    pub fn with_now(mut self, now: Timestamp) -> Self {
        self.now = Some(now);
        self
    }
}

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
        self.conn
            .execute_batch("COMMIT;")
            .map_err(|source| sqlite_err("commit sqlite transaction", &self.db_path, &source))?;
        Ok(self.stats)
    }

    /// Aborts and rolls back the staged SQLite transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] if `ROLLBACK` fails.
    pub fn abort(mut self) -> Result<(), StoreError> {
        self.finished = true;
        self.conn
            .execute_batch("ROLLBACK;")
            .map_err(|source| sqlite_err("rollback sqlite transaction", &self.db_path, &source))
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
    validate_commit_modes(expected_mode, &commit)?;

    let mut summary = StoreCompactionStats::default();
    let effective_now = commit
        .now
        .clone()
        .or_else(|| commit.journal_entry.as_ref().map(|e| e.recorded_at.clone()))
        .or_else(|| commit.state.map(|s| s.updated_at().clone()));

    let compacted_state = if let (Some(state), Some(policy)) = (commit.state, commit.retention) {
        let mut owned = state.clone();
        let compact_at = effective_now.as_ref().unwrap_or_else(|| state.updated_at());
        summary = owned.compact(compact_at, &policy);
        Some(owned)
    } else {
        None
    };
    let state_to_write = compacted_state.as_ref().or(commit.state);

    let conn = open_rw(db_path)?;
    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|source| sqlite_err("begin sqlite transaction", db_path, &source))?;

    let write_res = (|| -> Result<(), StoreError> {
        verify_existing_db_mode(&conn, expected_mode, db_path)?;
        if let Some(state) = state_to_write {
            write_machine_state_in_tx(&conn, state, None, db_path)?;
        }
        if let Some((mode, blocked)) = &commit.blocked {
            write_blocked_in_tx(&conn, *mode, blocked, db_path)?;
        }
        if let Some(observations) = &commit.observations {
            write_observations_in_tx(&conn, observations, db_path)?;
        }
        if let Some(mut entry) = commit.journal_entry {
            if entry.compaction.total_evicted() == 0 && summary.total_evicted() > 0 {
                entry.compaction = summary;
            }
            insert_pass_journal_in_tx(&conn, &entry, db_path)?;
        }
        if let (Some(policy), Some(now)) = (commit.retention, effective_now.as_ref()) {
            summary.pass_journal_entries_evicted =
                compact_pass_journal_in_tx(&conn, now, &policy, db_path)?;
        }
        Ok(())
    })();

    if let Err(err) = write_res {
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

pub fn compact_sqlite_store(
    db_path: &Path,
    expected_mode: RunMode,
    now: &Timestamp,
    policy: &StoreRetentionPolicy,
) -> Result<StoreCompactionStats, StoreError> {
    let conn = open_rw(db_path)?;
    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|source| sqlite_err("begin compaction transaction", db_path, &source))?;

    let res = (|| -> Result<StoreCompactionStats, StoreError> {
        verify_existing_db_mode(&conn, expected_mode, db_path)?;
        let mut summary = StoreCompactionStats::default();
        if let Some(mut state) = read_machine_state_rows(&conn, expected_mode, db_path)? {
            summary = state.compact(now, policy);
            write_machine_state_in_tx(&conn, &state, None, db_path)?;
        }
        summary.pass_journal_entries_evicted =
            compact_pass_journal_in_tx(&conn, now, policy, db_path)?;
        Ok(summary)
    })();

    match res {
        Ok(summary) => {
            conn.execute_batch("COMMIT;")
                .map_err(|source| sqlite_err("commit compaction transaction", db_path, &source))?;
            Ok(summary)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

fn validate_commit_modes(
    expected_mode: RunMode,
    commit: &PassCommit<'_>,
) -> Result<(), StoreError> {
    if let Some(state) = commit.state
        && state.mode() != expected_mode
    {
        return Err(StoreError::ModeMismatch {
            expected: expected_mode,
            found: state.mode(),
        });
    }
    if let Some((mode, _)) = &commit.blocked
        && *mode != expected_mode
    {
        return Err(StoreError::ModeMismatch {
            expected: expected_mode,
            found: *mode,
        });
    }
    if let Some(entry) = &commit.journal_entry
        && entry.mode != expected_mode
    {
        return Err(StoreError::ModeMismatch {
            expected: expected_mode,
            found: entry.mode,
        });
    }
    Ok(())
}
