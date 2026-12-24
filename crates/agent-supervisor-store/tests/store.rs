use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, EventId,
    NonEmptyText, Timestamp,
};
use std::{
    env,
    error::Error,
    ffi::OsStr,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};

use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HandledRecord, MachineState,
    RunLockAcquisition, RunMode, STATE_SCHEMA_VERSION, StateStore, StoreError, default_state_root,
    resolve_state_root,
};
use serde_json::{Value, json};

const HELPER_ROLE_ENV: &str = "AGENT_SUPERVISOR_STORE_TEST_ROLE";
const HELPER_ROOT_ENV: &str = "AGENT_SUPERVISOR_STORE_TEST_ROOT";
const HELPER_MODE_ENV: &str = "AGENT_SUPERVISOR_STORE_TEST_MODE";

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = env::temp_dir().join(format!("agent-supervisor-test-{label}-{pid}-{seq}"));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    const fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn as_mut(&mut self) -> Result<&mut Child, Box<dyn Error>> {
        self.child
            .as_mut()
            .ok_or_else(|| "child already consumed".into())
    }

    fn take(&mut self) -> Result<Child, Box<dyn Error>> {
        self.child
            .take()
            .ok_or_else(|| "child already consumed".into())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn text(raw: &str) -> Result<NonEmptyText, Box<dyn Error>> {
    Ok(NonEmptyText::parse(raw)?)
}

fn sample_event(suffix: &str) -> Result<EventId, Box<dyn Error>> {
    Ok(format!("github:SebastienElet/agent-supervisor#7:comment={suffix}").parse()?)
}

fn sample_decision(id: &str, created_at: &str) -> Result<DecisionRecord, Box<dyn Error>> {
    Ok(DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("handle_pr")?,
        vec![sample_event("IC_1")?],
        text("Review feedback needs action")?,
        ts(created_at)?,
    )?)
}

fn sample_large_state(
    mode: RunMode,
    updated_at: &str,
    prefix: &str,
    count: usize,
) -> Result<MachineState, Box<dyn Error>> {
    let mut state = MachineState::empty(mode, ts(updated_at)?);
    state.upsert_adapter(sample_adapter_result(updated_at)?);
    for idx in 0..count {
        let decision = DecisionRecord::new_pending(
            DecisionId::parse(format!("{prefix}-{idx:04}"))?,
            DecisionKind::parse("handle_pr")?,
            vec![sample_event(&format!("{prefix}_{idx}"))?],
            text(&format!(
                "Decision payload {prefix} #{idx} carrying enough bytes to make disk writes non-trivial"
            ))?,
            ts(updated_at)?,
        )?;
        state.insert_pending_decision(decision)?;
    }
    Ok(state)
}

fn sample_adapter_result(collected_at: &str) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: 1,
        adapter: AdapterId::Github,
        collected_at: ts(collected_at)?,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            12,
            Some(4988),
            Some(5000),
            Some(ts("2026-12-15T15:00:00Z")?),
        )?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?)
}

fn nz(v: u64) -> Result<NonZeroU64, Box<dyn Error>> {
    NonZeroU64::new(v).ok_or_else(|| "expected non-zero u64".into())
}

fn set_json_field(value: &mut Value, key: &str, field_value: Value) -> Result<(), Box<dyn Error>> {
    value
        .as_object_mut()
        .ok_or("expected JSON object")?
        .insert(key.to_owned(), field_value);
    Ok(())
}

fn parse_mode_env() -> Result<RunMode, Box<dyn Error>> {
    match env::var(HELPER_MODE_ENV)?.as_str() {
        "live" => Ok(RunMode::Live),
        "dry_run" => Ok(RunMode::DryRun),
        other => Err(format!("unexpected helper mode `{other}`").into()),
    }
}

fn emit_marker(marker: &str) -> Result<(), Box<dyn Error>> {
    let mut out = io::stdout().lock();
    writeln!(out, "MARKER:{marker}")?;
    out.flush()?;
    Ok(())
}

fn spawn_helper(
    test_fn_name: &str,
    role: &str,
    root: &Path,
    mode: RunMode,
) -> Result<ChildGuard, Box<dyn Error>> {
    let exe = env::current_exe()?;
    let child = Command::new(exe)
        .arg("--exact")
        .arg(test_fn_name)
        .arg("--nocapture")
        .env(HELPER_ROLE_ENV, role)
        .env(HELPER_ROOT_ENV, root)
        .env(HELPER_MODE_ENV, mode.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok(ChildGuard::new(child))
}

fn wait_for_marker(
    reader: &mut BufReader<impl Read>,
    prefix: &str,
) -> Result<String, Box<dyn Error>> {
    let mut line = String::new();
    let expected = format!("MARKER:{prefix}");
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Err(format!("child exited before emitting `{expected}`").into());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = trimmed.strip_prefix(&expected) {
            return Ok(rest.to_owned());
        }
    }
}

#[path = "store/lifecycle.rs"]
mod lifecycle;

#[path = "store/paths.rs"]
mod paths;

#[path = "store/state_dir_persistence.rs"]
mod state_dir_persistence;

#[test]
fn handled_record_readers_accept_extra_fields_and_validate_identity() -> Result<(), Box<dyn Error>>
{
    use agent_supervisor_store::claims::{
        ClaimAcquisition, ClaimError, ClaimNumber, ClaimStore, ExecutionId, ManualClock,
    };

    let temp = TempTestDir::new("legacy-handled")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    store.ensure_layout()?;
    let id = DecisionId::parse("legacy")?;
    let claims = ClaimStore::from_store(&store);
    let execution = ExecutionId::parse("work-bot")?;
    let clock = ManualClock::new(ts("2026-12-15T14:00:00Z")?);
    let acquire = || claims.try_acquire(&id, ClaimNumber::first(), &execution, &clock);
    let path = store.paths().handled_path(&id);
    let mut value = json!({
        "decision_id":"legacy", "handled_at":"2026-12-15T14:00:00Z",
        "outcome":"done", "reason":"complete", "action":"review", "note":"done", "pr":42,
    });
    fs::write(&path, serde_json::to_vec(&value)?)?;
    let expected = HandledRecord::new(id.clone(), ts("2026-12-15T14:00:00Z")?, None, None);
    assert_eq!(store.read_handled_record(&id)?, Some(expected.clone()));
    assert!(matches!(acquire()?, ClaimAcquisition::AlreadyHandled(record) if record == expected));
    *value.get_mut("decision_id").ok_or("decision_id")? = json!("other");
    fs::write(&path, serde_json::to_vec(&value)?)?;
    assert!(matches!(
        store.read_handled_record(&id),
        Err(StoreError::InvalidCombination { .. })
    ));
    assert!(matches!(
        acquire(),
        Err(ClaimError::LeaseIntegrityMismatch { .. })
    ));
    value.as_object_mut().ok_or("record")?.remove("handled_at");
    fs::write(&path, serde_json::to_vec(&value)?)?;
    assert!(matches!(
        store.read_handled_record(&id),
        Err(StoreError::InvalidJson { .. })
    ));
    assert!(matches!(acquire(), Err(ClaimError::InvalidJson { .. })));
    Ok(())
}

#[path = "store/persistence.rs"]
mod persistence;

#[path = "store/schema_compat.rs"]
mod schema_compat;

#[test]
fn helper_print_default_root() -> Result<(), Box<dyn Error>> {
    if env::var(HELPER_ROLE_ENV).ok().as_deref() != Some("print_default_root") {
        return Ok(());
    }
    let root = default_state_root()?;
    emit_marker(&format!("ROOT:{}", root.display()))?;
    Ok(())
}

#[test]
fn helper_hold_lock_and_save() -> Result<(), Box<dyn Error>> {
    if env::var(HELPER_ROLE_ENV).ok().as_deref() != Some("hold_lock") {
        return Ok(());
    }
    let root = PathBuf::from(env::var(HELPER_ROOT_ENV)?);
    let mode = parse_mode_env()?;
    let store = StateStore::new(root, mode);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("helper_hold_lock_and_save expected to acquire lock".into());
    };
    let mut state = MachineState::empty(mode, ts("2026-12-15T14:00:00Z")?);
    state.insert_pending_decision(sample_decision("holder-decision", "2026-12-15T14:00:00Z")?)?;
    lock.save_state(&state)?;

    emit_marker(&format!("LOCKED:{}", std::process::id()))?;

    let mut sink = Vec::new();
    let _ = io::stdin().read_to_end(&mut sink)?;
    lock.release()?;
    Ok(())
}

#[test]
fn helper_try_concurrent_run() -> Result<(), Box<dyn Error>> {
    if env::var(HELPER_ROLE_ENV).ok().as_deref() != Some("try_run") {
        return Ok(());
    }
    let root = PathBuf::from(env::var(HELPER_ROOT_ENV)?);
    let mode = parse_mode_env()?;
    let store = StateStore::new(root, mode);

    match store.try_acquire_run_lock()? {
        RunLockAcquisition::Busy => {
            emit_marker("BUSY")?;
        }
        RunLockAcquisition::Acquired(lock) => {
            let mut state = MachineState::empty(mode, ts("2026-12-15T14:05:00Z")?);
            state.insert_pending_decision(sample_decision(
                "concurrent-runner",
                "2026-12-15T14:05:00Z",
            )?)?;
            lock.save_state(&state)?;
            lock.release()?;
            emit_marker("ACQUIRED")?;
        }
    }
    Ok(())
}

#[test]
fn helper_stage_and_wait_for_kill() -> Result<(), Box<dyn Error>> {
    if env::var(HELPER_ROLE_ENV).ok().as_deref() != Some("stage_then_wait") {
        return Ok(());
    }
    let root = PathBuf::from(env::var(HELPER_ROOT_ENV)?);
    let mode = parse_mode_env()?;
    let store = StateStore::new(root, mode);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("helper_stage_and_wait_for_kill expected to acquire lock".into());
    };
    let next_state = sample_large_state(mode, "2026-12-15T14:05:00Z", "interrupted", 10)?;
    let staged = lock.stage_state(&next_state)?;
    emit_marker(&format!("STAGED:{}", staged.temp_path().display()))?;

    let mut sink = Vec::new();
    let _ = io::stdin().read_to_end(&mut sink)?;
    staged.abort()?;
    lock.release()?;
    Ok(())
}

#[test]
fn helper_continuous_atomic_writer() -> Result<(), Box<dyn Error>> {
    if env::var(HELPER_ROLE_ENV).ok().as_deref() != Some("write_loop") {
        return Ok(());
    }
    let root = PathBuf::from(env::var(HELPER_ROOT_ENV)?);
    let mode = parse_mode_env()?;
    let store = StateStore::new(root, mode);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("helper_continuous_atomic_writer expected to acquire lock".into());
    };
    let state_a = sample_large_state(mode, "2026-12-15T14:20:00Z", "loop-a", 120)?;
    let state_b = sample_large_state(mode, "2026-12-15T14:21:00Z", "loop-b", 120)?;

    lock.save_state(&state_a)?;
    emit_marker("WRITING")?;

    let mut flip = true;
    for _ in 0..5_000_u32 {
        if flip {
            lock.save_state(&state_b)?;
        } else {
            lock.save_state(&state_a)?;
        }
        flip = !flip;
    }

    lock.release()?;
    Ok(())
}
