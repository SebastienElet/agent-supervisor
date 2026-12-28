use std::{
    env,
    error::Error,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use agent_supervisor_store::store::{PassCommit, RunLockAcquisition, RunMode, StateStore};
use serde_json::{Value, json};

use super::{TempDir, build_state_with_intention, sample_journal_entry};

const CRASH_HELPER_ROLE_ENV: &str = "AGENT_SUPERVISOR_SQLITE_CRASH_ROLE";
const CRASH_HELPER_ROOT_ENV: &str = "AGENT_SUPERVISOR_SQLITE_CRASH_ROOT";

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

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
    Ok(ChildGuard(Some(child)))
}

#[test]
fn staged_pass_commit_is_atomic_across_state_intentions_blocked_observations_and_journal()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("atomic-pass-commit")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock".into());
    };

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
    assert_eq!(store.load_state()?, Some(state_v1.clone()));
    assert_eq!(
        store.read_blocked_file::<Value>()?,
        Some(blocked_v1.clone())
    );
    assert_eq!(store.load_observations::<Value>()?, Some(obs_v1.clone()));
    assert_eq!(store.load_pass_journal(None)?.len(), 1);

    staged_abort.abort()?;
    assert_eq!(store.load_state()?, Some(state_v1.clone()));
    assert_eq!(
        store.read_blocked_file::<Value>()?,
        Some(blocked_v1.clone())
    );
    assert_eq!(store.load_observations::<Value>()?, Some(obs_v1.clone()));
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
    assert_eq!(store.load_state()?, Some(state_v1));
    assert_eq!(store.read_blocked_file::<Value>()?, Some(blocked_v1));
    assert_eq!(store.load_observations::<Value>()?, Some(obs_v1));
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

    assert_eq!(store.load_state()?, Some(state_v2));
    assert_eq!(store.read_blocked_file::<Value>()?, Some(blocked_v2));
    assert_eq!(store.load_observations::<Value>()?, Some(obs_v2));
    let journal = store.load_pass_journal(None)?;
    assert_eq!(journal.len(), 2);
    assert_eq!(journal.first().map(|e| e.pass_id.as_str()), Some("pass-1"));
    assert_eq!(journal.get(1).map(|e| e.pass_id.as_str()), Some("pass-2"));
    assert_eq!(journal.get(1).map(|e| e.intentions_in_flight), Some(1));
    Ok(())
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
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("expected baseline lock".into());
        };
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
        .0
        .as_mut()
        .and_then(|child| child.stdout.take())
        .ok_or("missing helper stdout")?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Err("helper exited before staging pass".into());
        }
        if line.trim() == "MARKER:STAGED_PASS" {
            break;
        }
    }

    assert_eq!(store.load_state()?, Some(state_v1.clone()));
    assert_eq!(
        store.read_blocked_file::<Value>()?,
        Some(blocked_v1.clone())
    );
    assert_eq!(store.load_observations::<Value>()?, Some(obs_v1.clone()));
    assert_eq!(store.load_pass_journal(None)?.len(), 1);

    let mut raw_child = helper.0.take().ok_or("helper missing")?;
    raw_child.kill()?;
    let status = raw_child.wait()?;
    assert!(!status.success(), "expected SIGKILL exit status");

    assert_eq!(store.load_state()?, Some(state_v1));
    assert_eq!(store.read_blocked_file::<Value>()?, Some(blocked_v1));
    assert_eq!(store.load_observations::<Value>()?, Some(obs_v1));
    let journal_after_crash = store.load_pass_journal(None)?;
    assert_eq!(journal_after_crash.len(), 1);
    assert_eq!(
        journal_after_crash.first().map(|e| e.pass_id.as_str()),
        Some("pass-baseline")
    );

    let RunLockAcquisition::Acquired(recovery_lock) = store.try_acquire_run_lock()? else {
        return Err("expected immediate lock recovery after SIGKILL".into());
    };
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
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("helper failed to acquire run lock".into());
    };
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
    let mut out = io::stdout().lock();
    writeln!(out, "MARKER:STAGED_PASS")?;
    out.flush()?;

    let mut sink = Vec::new();
    let _ = io::stdin().read_to_end(&mut sink)?;
    staged.abort()?;
    lock.release()?;
    Ok(())
}
