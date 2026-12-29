use std::{
    env,
    error::Error,
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use agent_supervisor_store::store::{PassCommit, RunMode, StateStore};
use serde_json::json;

use crate::store_support::{ChildGuard, emit_marker, wait_for_marker};

use super::{
    TempDir, acquire_lock, assert_store_entities, build_state_with_intention, sample_journal_entry,
};

const CRASH_HELPER_ROLE_ENV: &str = "AGENT_SUPERVISOR_SQLITE_CRASH_ROLE";
const CRASH_HELPER_ROOT_ENV: &str = "AGENT_SUPERVISOR_SQLITE_CRASH_ROOT";

fn spawn_crash_helper(role: &str, root: &Path) -> Result<ChildGuard, Box<dyn Error>> {
    let exe = env::current_exe()?;
    let child = Command::new(exe)
        .arg("--exact")
        .arg("sqlite_wal::crash_atomicity::helper_stage_multi_entity_pass_and_wait")
        .arg("--nocapture")
        .env(CRASH_HELPER_ROLE_ENV, role)
        .env(CRASH_HELPER_ROOT_ENV, root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok(ChildGuard::new(child))
}

#[test]
fn sigkill_mid_pass_transaction_rolls_back_all_entities_atomically() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("sigkill-multi-entity")?;
    let store = StateStore::new(dir.path(), RunMode::Live);

    let state_v1 =
        build_state_with_intention(RunMode::Live, "2026-12-28T10:00:00Z", "10", "dec-10")?;
    let blocked_v1 = json!({"schema_version": 1, "mode": "live", "updated_at": "2026-12-28T10:00:00Z", "works": {}});
    let obs_v1 = json!({"state_updated_at": "2026-12-28T10:00:00Z", "passes": [{"outcome": "baseline_initialized"}]});
    let journal_v1 = sample_journal_entry(
        "pass-baseline",
        RunMode::Live,
        "2026-12-28T10:00:00Z",
        "baseline_initialized",
        &state_v1,
    )?;
    {
        let lock = acquire_lock(&store)?;
        let _ = lock.commit_pass(
            PassCommit::new()
                .with_state(&state_v1)
                .with_blocked(RunMode::Live, &blocked_v1)?
                .with_observations(&obs_v1)?
                .with_journal(journal_v1),
        )?;
        lock.release()?;
    }

    let mut helper = spawn_crash_helper("stage_pass_and_wait", dir.path())?;
    let stdout = helper
        .as_mut()?
        .stdout
        .take()
        .ok_or("missing helper stdout")?;
    let mut reader = BufReader::new(stdout);
    let _ = wait_for_marker(&mut reader, "STAGED_PASS")?;

    assert_store_entities(&store, &state_v1, &blocked_v1, &obs_v1)?;
    assert_eq!(store.load_pass_journal(None)?.len(), 1);

    let mut raw_child = helper.take()?;
    raw_child.kill()?;
    let status = raw_child.wait()?;
    assert!(!status.success(), "expected SIGKILL exit status");

    assert_store_entities(&store, &state_v1, &blocked_v1, &obs_v1)?;
    let journal_after_crash = store.load_pass_journal(None)?;
    assert_eq!(journal_after_crash.len(), 1);
    assert_eq!(
        journal_after_crash.first().map(|e| e.pass_id.as_str()),
        Some("pass-baseline")
    );

    let recovery_lock = acquire_lock(&store)?;
    let state_v3 =
        build_state_with_intention(RunMode::Live, "2026-12-28T10:10:00Z", "30", "dec-30")?;
    let journal_v3 = sample_journal_entry(
        "pass-recovered",
        RunMode::Live,
        "2026-12-28T10:10:00Z",
        "evaluated",
        &state_v3,
    )?;
    let _ = recovery_lock.commit_pass(
        PassCommit::new()
            .with_state(&state_v3)
            .with_journal(journal_v3),
    )?;
    recovery_lock.release()?;

    assert_eq!(store.load_state()?, Some(state_v3));
    let journal_final = store.load_pass_journal(None)?;
    assert_eq!(journal_final.len(), 2);
    assert_eq!(
        journal_final.get(1).map(|e| e.pass_id.as_str()),
        Some("pass-recovered")
    );
    Ok(())
}

#[test]
fn helper_stage_multi_entity_pass_and_wait() -> Result<(), Box<dyn Error>> {
    if env::var(CRASH_HELPER_ROLE_ENV).ok().as_deref() != Some("stage_pass_and_wait") {
        return Ok(());
    }
    let root = PathBuf::from(env::var(CRASH_HELPER_ROOT_ENV)?);
    let store = StateStore::new(root, RunMode::Live);
    let lock = acquire_lock(&store)?;
    let state_v2 =
        build_state_with_intention(RunMode::Live, "2026-12-28T10:05:00Z", "20", "dec-20")?;
    let blocked_v2 = json!({"schema_version": 1, "mode": "live", "updated_at": "2026-12-28T10:05:00Z", "works": {"pr:20": {}}});
    let obs_v2 =
        json!({"state_updated_at": "2026-12-28T10:05:00Z", "passes": [{"outcome": "crashed"}]});
    let journal_v2 = sample_journal_entry(
        "pass-crashed",
        RunMode::Live,
        "2026-12-28T10:05:00Z",
        "evaluated",
        &state_v2,
    )?;

    let staged = lock.stage_pass(
        PassCommit::new()
            .with_state(&state_v2)
            .with_blocked(RunMode::Live, &blocked_v2)?
            .with_observations(&obs_v2)?
            .with_journal(journal_v2),
    )?;
    emit_marker("STAGED_PASS")?;

    let mut sink = Vec::new();
    let _ = io::stdin().read_to_end(&mut sink)?;
    staged.abort()?;
    lock.release()?;
    Ok(())
}
