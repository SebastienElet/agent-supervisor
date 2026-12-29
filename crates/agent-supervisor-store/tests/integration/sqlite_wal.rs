mod crash_atomicity;
mod import_errors;
mod import_rollback;
mod retention;
mod staged_pass;

use std::{error::Error, fs};

use agent_supervisor_domain::{CoordinatorId, EventId, NonEmptyText, lifecycle::IntentionKind};
use agent_supervisor_store::{
    journal::PassJournalEntry,
    lifecycle::IntentionTarget,
    retention::StoreCompactionStats,
    store::{
        DecisionId, DecisionKind, DecisionRecord, MachineState, PassCommit, RunMode, StateStore,
    },
};

pub(crate) use crate::store_support::{
    TempTestDir as TempDir, acquire_lock, assert_store_entities, github_item, ts,
};

pub(crate) fn sample_event(suffix: &str) -> Result<EventId, Box<dyn Error>> {
    Ok(format!("github:acme-corp/service#42:comment={suffix}").parse()?)
}

pub(crate) fn pending_decision(id: &str, at: &str) -> Result<DecisionRecord, Box<dyn Error>> {
    Ok(DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("handle_pr")?,
        vec![sample_event(id)?],
        NonEmptyText::parse(format!("Decision {id}"))?,
        ts(at)?,
    )?)
}

pub(crate) fn handled_decision(id: &str, at: &str) -> Result<DecisionRecord, Box<dyn Error>> {
    let mut record = pending_decision(id, at)?;
    let timestamp = ts(at)?;
    record.mark_sent(timestamp.clone())?;
    record.mark_handled(timestamp, None, None)?;
    Ok(record)
}

pub(crate) fn build_state_with_intention(
    mode: RunMode,
    at: &str,
    ticket: &str,
    decision_id: &str,
) -> Result<MachineState, Box<dyn Error>> {
    let timestamp = ts(at)?;
    let mut state = MachineState::empty(mode, timestamp.clone());
    state.insert_pending_decision(pending_decision(decision_id, at)?)?;
    let item = github_item("acme-corp/service", ticket, 1)?;
    state
        .lifecycles_mut()
        .entry_or_create(item.clone(), timestamp.clone());
    let _ = state.lifecycles_mut().register_pending_intention(
        &item,
        IntentionKind::StartSession,
        CoordinatorId::parse("supervisor-live")?,
        IntentionTarget {
            decision_id: Some(decision_id.to_owned()),
            branch: Some(format!("issue-{ticket}-workflow")),
            terminal_id: None,
            pane_id: None,
        },
        timestamp,
        300,
    )?;
    Ok(state)
}

pub(crate) fn sample_journal_entry(
    pass_id: &str,
    mode: RunMode,
    at: &str,
    status: &str,
    state: &MachineState,
) -> Result<PassJournalEntry, Box<dyn Error>> {
    let intentions = PassJournalEntry::snapshot_intentions(state.lifecycles());
    Ok(PassJournalEntry {
        pass_seq: None,
        pass_id: pass_id.to_owned(),
        mode,
        recorded_at: ts(at)?,
        status: status.to_owned(),
        state_updated_at: Some(state.updated_at().clone()),
        decisions_created: state.decisions().len(),
        decisions_obsoleted: 0,
        intentions_in_flight: intentions.len(),
        intentions,
        errors: Vec::new(),
        compaction: StoreCompactionStats::default(),
    })
}

#[test]
fn sqlite_wal_pragmas_and_readonly_isolation_are_enforced() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("pragmas")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    assert_eq!(store.inspect_sqlite_pragmas()?, None);

    let lock = acquire_lock(&store)?;
    let state = build_state_with_intention(RunMode::Live, "2026-12-28T10:00:00Z", "351", "dec-1")?;
    let journal = sample_journal_entry(
        "pass-1",
        RunMode::Live,
        "2026-12-28T10:00:00Z",
        "evaluated",
        &state,
    )?;
    let commit = PassCommit::new().with_state(&state).with_journal(journal);
    let _ = lock.commit_pass(commit)?;
    lock.release()?;

    let pragmas = store
        .inspect_sqlite_pragmas()?
        .ok_or("expected sqlite pragmas")?;
    assert!(
        pragmas.journal_mode.eq_ignore_ascii_case("wal"),
        "expected WAL journal_mode, got `{}`",
        pragmas.journal_mode
    );
    assert_eq!(
        pragmas.synchronous, 2,
        "expected PRAGMA synchronous = FULL (2)"
    );
    assert!(pragmas.foreign_keys, "expected PRAGMA foreign_keys = ON");
    #[cfg(target_os = "macos")]
    assert_eq!(
        pragmas.fullfsync,
        Some(true),
        "expected PRAGMA fullfsync = ON on macOS"
    );

    let db_bytes_before = fs::read(store.paths().database_file())?;
    assert_eq!(store.load_state()?, Some(state));
    assert_eq!(store.load_pass_journal(None)?.len(), 1);
    assert_eq!(fs::read(store.paths().database_file())?, db_bytes_before);
    assert!(!store.paths().wal_file().exists());
    assert!(!store.paths().shm_file().exists());
    Ok(())
}
