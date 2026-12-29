use std::error::Error;

use agent_supervisor_store::store::{PassCommit, RunMode, StateStore};
use serde_json::json;

use super::{
    TempDir, acquire_lock, assert_store_entities, build_state_with_intention, sample_journal_entry,
};

#[test]
fn staged_pass_commit_is_atomic_across_state_intentions_blocked_observations_and_journal()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("atomic-pass-commit")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let lock = acquire_lock(&store)?;

    let state_v1 = build_state_with_intention(RunMode::Live, "2026-12-28T10:00:00Z", "1", "dec-1")?;
    let blocked_v1 = json!({"schema_version": 1, "mode": "live", "updated_at": "2026-12-28T10:00:00Z", "works": {}});
    let obs_v1 = json!({"state_updated_at": "2026-12-28T10:00:00Z", "passes": [{"outcome": "baseline_initialized"}]});
    let journal_v1 = sample_journal_entry(
        "pass-1",
        RunMode::Live,
        "2026-12-28T10:00:00Z",
        "baseline_initialized",
        &state_v1,
    )?;

    let commit_v1 = PassCommit::new()
        .with_state(&state_v1)
        .with_blocked(RunMode::Live, &blocked_v1)?
        .with_observations(&obs_v1)?
        .with_journal(journal_v1);
    let _ = lock.commit_pass(commit_v1)?;

    let state_v2 = build_state_with_intention(RunMode::Live, "2026-12-28T10:05:00Z", "2", "dec-2")?;
    let blocked_v2 = json!({"schema_version": 1, "mode": "live", "updated_at": "2026-12-28T10:05:00Z", "works": {"pr:2": {}}});
    let obs_v2 =
        json!({"state_updated_at": "2026-12-28T10:05:00Z", "passes": [{"outcome": "evaluated"}]});
    let journal_v2 = sample_journal_entry(
        "pass-2",
        RunMode::Live,
        "2026-12-28T10:05:00Z",
        "evaluated",
        &state_v2,
    )?;

    let staged_abort = lock.stage_pass(
        PassCommit::new()
            .with_state(&state_v2)
            .with_blocked(RunMode::Live, &blocked_v2)?
            .with_observations(&obs_v2)?
            .with_journal(journal_v2.clone()),
    )?;
    assert_store_entities(&store, &state_v1, &blocked_v1, &obs_v1)?;
    assert_eq!(store.load_pass_journal(None)?.len(), 1);

    staged_abort.abort()?;
    assert_store_entities(&store, &state_v1, &blocked_v1, &obs_v1)?;
    assert_eq!(store.load_pass_journal(None)?.len(), 1);

    {
        let _staged_drop = lock.stage_pass(
            PassCommit::new()
                .with_state(&state_v2)
                .with_blocked(RunMode::Live, &blocked_v2)?
                .with_observations(&obs_v2)?
                .with_journal(journal_v2.clone()),
        )?;
    }
    assert_store_entities(&store, &state_v1, &blocked_v1, &obs_v1)?;
    assert_eq!(store.load_pass_journal(None)?.len(), 1);

    let staged_commit = lock.stage_pass(
        PassCommit::new()
            .with_state(&state_v2)
            .with_blocked(RunMode::Live, &blocked_v2)?
            .with_observations(&obs_v2)?
            .with_journal(journal_v2),
    )?;
    let _ = staged_commit.commit()?;
    lock.release()?;

    assert_store_entities(&store, &state_v2, &blocked_v2, &obs_v2)?;
    let journal = store.load_pass_journal(None)?;
    assert_eq!(journal.len(), 2);
    assert_eq!(journal.first().map(|e| e.pass_id.as_str()), Some("pass-1"));
    assert_eq!(journal.get(1).map(|e| e.pass_id.as_str()), Some("pass-2"));
    assert_eq!(journal.get(1).map(|e| e.intentions_in_flight), Some(1));
    Ok(())
}
