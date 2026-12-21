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

use agent_supervisor::{
    state::{
        AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, EventId,
        NonEmptyText, Timestamp,
    },
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HandledRecord, MachineState,
        RunLockAcquisition, RunMode, STATE_SCHEMA_VERSION, StateStore, StoreError,
        default_state_root, resolve_state_root,
    },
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

#[test]
fn decision_identifiers_and_kinds_enforce_safe_canonical_formats() -> Result<(), Box<dyn Error>> {
    for valid in ["dec-1", "DEC_2026.01", "a", "01JABC-xyz_9"] {
        assert_eq!(DecisionId::parse(valid)?.as_str(), valid);
    }
    for invalid in [
        "",
        ".hidden",
        "..",
        "a..b",
        "../escape",
        "dir/file",
        "dir\\file",
        "with space",
        "-leading-dash",
        "_leading-underscore",
        "line\nbreak",
    ] {
        assert!(
            DecisionId::parse(invalid).is_err(),
            "expected DecisionId `{invalid}` to be rejected"
        );
    }

    for valid in ["handle_pr", "relaunch-agent", "ask_human2"] {
        assert_eq!(DecisionKind::parse(valid)?.as_str(), valid);
    }
    for invalid in ["", "HandlePr", "1numeric", "with space", "a/b"] {
        assert!(
            DecisionKind::parse(invalid).is_err(),
            "expected DecisionKind `{invalid}` to be rejected"
        );
    }

    Ok(())
}

#[test]
fn decision_lifecycle_supports_pending_sent_claimed_requeue_handled_and_obsolete()
-> Result<(), Box<dyn Error>> {
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    state.upsert_adapter(sample_adapter_result("2026-12-15T14:00:00Z")?);

    let d1 = DecisionId::parse("dec-1")?;
    let d2 = DecisionId::parse("dec-2")?;
    let d3 = DecisionId::parse("dec-3")?;
    state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:00:00Z")?)?;
    state.insert_pending_decision(sample_decision("dec-2", "2026-12-15T14:01:00Z")?)?;
    state.insert_pending_decision(sample_decision("dec-3", "2026-12-15T14:02:00Z")?)?;

    state.mark_decision_sent(&d1, ts("2026-12-15T14:03:00Z")?)?;
    state.mark_decision_claimed(&d1, nz(1)?, ts("2026-12-15T14:04:00Z")?)?;
    state.requeue_decision_pending(
        &d1,
        ts("2026-12-15T14:25:00Z")?,
        text("Lease expired without action traces")?,
    )?;
    state.mark_decision_sent(&d1, ts("2026-12-15T14:26:00Z")?)?;
    state.mark_decision_claimed(&d1, nz(2)?, ts("2026-12-15T14:27:00Z")?)?;
    state.mark_decision_handled(
        &d1,
        ts("2026-12-15T14:30:00Z")?,
        Some(nz(2)?),
        Some(text("Comment posted and PR updated")?),
    )?;

    state.mark_decision_sent(&d2, ts("2026-12-15T14:03:00Z")?)?;
    state.mark_decision_handled(&d2, ts("2026-12-15T14:05:00Z")?, Some(nz(1)?), None)?;

    state.mark_decision_obsolete(
        &d3,
        ts("2026-12-15T14:06:00Z")?,
        text("PR merged before wake-up")?,
    )?;

    assert!(state.decisions().is_empty());
    assert_eq!(state.history().len(), 3);
    assert_eq!(
        state.historical_decision(&d1).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert_eq!(
        state
            .historical_decision(&d1)
            .and_then(DecisionRecord::last_claim_number),
        Some(nz(2)?)
    );
    assert_eq!(
        state.historical_decision(&d2).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert_eq!(
        state.historical_decision(&d3).map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );

    let serialized = serde_json::to_string_pretty(&state)?;
    let parsed: MachineState = serde_json::from_str(&serialized)?;
    assert_eq!(parsed, state);
    assert_eq!(parsed.schema_version(), STATE_SCHEMA_VERSION);

    Ok(())
}

#[test]
fn decision_lifecycle_rejects_invalid_transitions_regressions_and_duplicates()
-> Result<(), Box<dyn Error>> {
    assert!(matches!(
        DecisionRecord::new_pending(
            DecisionId::parse("empty-events")?,
            DecisionKind::parse("handle_pr")?,
            Vec::new(),
            text("No events")?,
            ts("2026-12-15T14:00:00Z")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));
    let ev = sample_event("IC_DUP")?;
    assert!(matches!(
        DecisionRecord::new_pending(
            DecisionId::parse("dup-events")?,
            DecisionKind::parse("handle_pr")?,
            vec![ev.clone(), ev],
            text("Duplicate events")?,
            ts("2026-12-15T14:00:00Z")?,
        ),
        Err(StoreError::InvalidCombination { .. })
    ));

    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    let d1 = DecisionId::parse("dec-1")?;
    state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:00:00Z")?)?;

    assert!(matches!(
        state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:01:00Z")?),
        Err(StoreError::DuplicateDecision { .. })
    ));

    assert!(matches!(
        state.mark_decision_claimed(&d1, nz(1)?, ts("2026-12-15T14:01:00Z")?),
        Err(StoreError::InvalidTransition {
            from: "pending",
            to: "claimed"
        })
    ));
    assert!(matches!(
        state.mark_decision_handled(&d1, ts("2026-12-15T14:01:00Z")?, None, None),
        Err(StoreError::InvalidTransition {
            from: "pending",
            to: "handled"
        })
    ));

    assert!(matches!(
        state.mark_decision_sent(&d1, ts("2026-12-15T13:59:59Z")?),
        Err(StoreError::InvalidCombination { .. })
    ));

    state.mark_decision_sent(&d1, ts("2026-12-15T14:01:00Z")?)?;
    state.mark_decision_claimed(&d1, nz(2)?, ts("2026-12-15T14:02:00Z")?)?;
    assert!(matches!(
        state.mark_decision_handled(&d1, ts("2026-12-15T14:03:00Z")?, Some(nz(1)?), None),
        Err(StoreError::ClaimNumberNotIncreasing {
            previous: 2,
            attempted: 1
        })
    ));

    state.requeue_decision_pending(&d1, ts("2026-12-15T14:23:00Z")?, text("Lease expired")?)?;
    state.mark_decision_sent(&d1, ts("2026-12-15T14:24:00Z")?)?;
    assert!(matches!(
        state.mark_decision_claimed(&d1, nz(2)?, ts("2026-12-15T14:25:00Z")?),
        Err(StoreError::ClaimNumberNotIncreasing {
            previous: 2,
            attempted: 2
        })
    ));
    assert!(matches!(
        state.mark_decision_claimed(&d1, nz(1)?, ts("2026-12-15T14:25:00Z")?),
        Err(StoreError::ClaimNumberNotIncreasing {
            previous: 2,
            attempted: 1
        })
    ));

    state.mark_decision_obsolete(
        &d1,
        ts("2026-12-15T14:26:00Z")?,
        text("PR closed manually")?,
    )?;
    assert!(matches!(
        state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:27:00Z")?),
        Err(StoreError::DuplicateDecision { .. })
    ));
    assert!(matches!(
        state.mark_decision_sent(&d1, ts("2026-12-15T14:27:00Z")?),
        Err(StoreError::DecisionNotFound { .. })
    ));

    let mut terminal = state
        .historical_decision(&d1)
        .ok_or("expected dec-1 in history")?
        .clone();
    assert!(matches!(
        terminal.mark_sent(ts("2026-12-15T14:27:00Z")?),
        Err(StoreError::InvalidTransition {
            from: "obsolete",
            to: "sent"
        })
    ));

    Ok(())
}

#[test]
fn machine_state_deserialization_rejects_corrupt_or_inconsistent_json() -> Result<(), Box<dyn Error>>
{
    let base: Value = json!({
        "schema_version": 1,
        "mode": "live",
        "updated_at": "2026-12-15T14:00:00Z",
        "adapters": {},
        "decisions": [],
        "history": []
    });
    assert!(serde_json::from_value::<MachineState>(base.clone()).is_ok());

    let mut wrong_version = base.clone();
    set_json_field(&mut wrong_version, "schema_version", json!(99))?;
    assert!(serde_json::from_value::<MachineState>(wrong_version).is_err());

    let mut unknown_field = base.clone();
    set_json_field(&mut unknown_field, "unexpected", json!(true))?;
    assert!(serde_json::from_value::<MachineState>(unknown_field).is_err());

    let mut adapter_key_mismatch = base.clone();
    set_json_field(
        &mut adapter_key_mismatch,
        "adapters",
        json!({
            "linear": serde_json::to_value(sample_adapter_result("2026-12-15T14:00:00Z")?)?
        }),
    )?;
    assert!(serde_json::from_value::<MachineState>(adapter_key_mismatch).is_err());

    let mut future_decision = base.clone();
    set_json_field(
        &mut future_decision,
        "decisions",
        json!([{
            "id": "dec-future",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "pending",
            "created_at": "2026-12-15T14:10:00Z",
            "updated_at": "2026-12-15T14:10:00Z",
            "last_claim_number": null,
            "transitions": []
        }]),
    )?;
    assert!(serde_json::from_value::<MachineState>(future_decision).is_err());

    let mut obsolete_in_active = base.clone();
    set_json_field(
        &mut obsolete_in_active,
        "updated_at",
        json!("2026-12-15T14:05:00Z"),
    )?;
    set_json_field(
        &mut obsolete_in_active,
        "decisions",
        json!([{
            "id": "dec-1",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "obsolete",
            "created_at": "2026-12-15T14:00:00Z",
            "updated_at": "2026-12-15T14:01:00Z",
            "last_claim_number": null,
            "transitions": [{
                "from": "pending",
                "to": "obsolete",
                "at": "2026-12-15T14:01:00Z",
                "claim_number": null,
                "reason": "PR merged"
            }]
        }]),
    )?;
    assert!(serde_json::from_value::<MachineState>(obsolete_in_active).is_err());

    let mut pending_in_history = base;
    set_json_field(
        &mut pending_in_history,
        "history",
        json!([{
            "id": "dec-2",
            "kind": "handle_pr",
            "event_ids": ["github:SebastienElet/agent-supervisor#7:comment=IC_1"],
            "summary": "Review feedback",
            "status": "pending",
            "created_at": "2026-12-15T14:00:00Z",
            "updated_at": "2026-12-15T14:00:00Z",
            "last_claim_number": null,
            "transitions": []
        }]),
    )?;
    assert!(serde_json::from_value::<MachineState>(pending_in_history).is_err());

    let record = HandledRecord::new(
        DecisionId::parse("dec-1")?,
        ts("2026-12-15T14:30:00Z")?,
        Some(nz(2)?),
        Some(text("Merged PR")?),
    );
    let parsed: HandledRecord = serde_json::from_str(&serde_json::to_string(&record)?)?;
    assert_eq!(parsed, record);

    Ok(())
}

#[test]
fn default_root_resolution_uses_xdg_or_home_local_state_and_rejects_relative()
-> Result<(), Box<dyn Error>> {
    assert_eq!(
        resolve_state_root(None, Some(OsStr::new("/Users/sebastien")))?,
        PathBuf::from("/Users/sebastien/.local/state/agent-supervisor")
    );
    assert_eq!(
        resolve_state_root(
            Some(OsStr::new("/var/lib/custom-state")),
            Some(OsStr::new("/Users/sebastien"))
        )?,
        PathBuf::from("/var/lib/custom-state/agent-supervisor")
    );
    assert_eq!(
        resolve_state_root(
            Some(OsStr::new("relative/state")),
            Some(OsStr::new("/Users/sebastien"))
        )?,
        PathBuf::from("/Users/sebastien/.local/state/agent-supervisor")
    );
    assert!(matches!(
        resolve_state_root(None, None),
        Err(StoreError::MissingHomeDirectory)
    ));
    assert!(matches!(
        resolve_state_root(Some(OsStr::new("")), Some(OsStr::new("relative/home"))),
        Err(StoreError::MissingHomeDirectory)
    ));

    let temp = TempTestDir::new("default-root-env")?;
    let exe = env::current_exe()?;
    let output = Command::new(exe)
        .arg("--exact")
        .arg("helper_print_default_root")
        .arg("--nocapture")
        .env(HELPER_ROLE_ENV, "print_default_root")
        .env("HOME", temp.path())
        .env_remove("XDG_STATE_HOME")
        .output()?;
    assert!(
        output.status.success(),
        "helper_print_default_root failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    let expected = temp
        .path()
        .join(".local")
        .join("state")
        .join("agent-supervisor");
    assert!(
        stdout.contains(&format!("MARKER:ROOT:{}", expected.display())),
        "expected default root `{}` in stdout:\n{stdout}",
        expected.display()
    );
    Ok(())
}

#[test]
fn dry_run_and_live_stores_remain_strictly_isolated_in_paths_locks_and_payloads()
-> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("dry-run-isolation")?;
    let live = StateStore::new(temp.path(), RunMode::Live);
    let dry = StateStore::new(temp.path(), RunMode::DryRun);

    assert_eq!(live.paths().state_file(), temp.path().join("state.json"));
    assert_eq!(live.paths().claims_dir(), temp.path().join("claims"));
    assert_eq!(live.paths().handled_dir(), temp.path().join("handled"));
    assert_eq!(
        dry.paths().state_file(),
        temp.path().join("dry-run").join("state.json")
    );
    assert_eq!(
        dry.paths().claims_dir(),
        temp.path().join("dry-run").join("claims")
    );
    assert_eq!(
        dry.paths().handled_dir(),
        temp.path().join("dry-run").join("handled")
    );

    let RunLockAcquisition::Acquired(dry_lock) = dry.try_acquire_run_lock()? else {
        return Err("expected dry-run lock acquisition".into());
    };
    let mut dry_state = MachineState::empty(RunMode::DryRun, ts("2026-12-15T14:00:00Z")?);
    dry_state.insert_pending_decision(sample_decision("dry-dec-1", "2026-12-15T14:00:00Z")?)?;
    dry_lock.save_state(&dry_state)?;

    assert!(dry.paths().state_file().exists());
    assert!(!live.paths().state_file().exists());
    assert!(!live.paths().lock_file().exists());
    assert!(!live.paths().claims_dir().exists());
    assert!(!live.paths().handled_dir().exists());
    assert_eq!(live.load_state()?, None);

    let RunLockAcquisition::Acquired(live_lock) = live.try_acquire_run_lock()? else {
        return Err("expected live lock acquisition while dry-run holds its own lock".into());
    };
    live_lock.ensure_layout()?;
    assert!(live.paths().claims_dir().is_dir());
    assert!(live.paths().handled_dir().is_dir());

    assert!(matches!(
        live_lock.save_state(&dry_state),
        Err(StoreError::ModeMismatch {
            expected: RunMode::Live,
            found: RunMode::DryRun
        })
    ));
    assert!(!live.paths().state_file().exists());

    let mut live_state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:05:00Z")?);
    live_state.insert_pending_decision(sample_decision("live-dec-1", "2026-12-15T14:05:00Z")?)?;
    assert!(matches!(
        dry_lock.save_state(&live_state),
        Err(StoreError::ModeMismatch {
            expected: RunMode::DryRun,
            found: RunMode::Live
        })
    ));

    live_lock.save_state(&live_state)?;
    assert_eq!(live.load_state()?, Some(live_state));
    assert_eq!(dry.load_state()?, Some(dry_state));

    fs::copy(dry.paths().state_file(), live.paths().state_file())?;
    assert!(matches!(
        live.load_state(),
        Err(StoreError::ModeMismatch {
            expected: RunMode::Live,
            found: RunMode::DryRun
        })
    ));

    dry_lock.release()?;
    live_lock.release()?;
    Ok(())
}

#[test]
fn handled_records_are_atomic_idempotent_and_reject_conflicts() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("handled-records")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };

    let d1 = DecisionId::parse("dec-1")?;
    let d2 = DecisionId::parse("dec-2")?;
    let d3 = DecisionId::parse("dec-3")?;
    let rec1 = HandledRecord::new(
        d1.clone(),
        ts("2026-12-15T14:10:00Z")?,
        Some(nz(1)?),
        Some(text("Relaunched worker")?),
    );
    let rec2 = HandledRecord::new(d2.clone(), ts("2026-12-15T14:12:00Z")?, None, None);

    let path1 = lock.write_handled_record(&rec1)?;
    assert_eq!(path1, store.paths().handled_path(&d1));
    assert_eq!(store.read_handled_record(&d1)?, Some(rec1.clone()));

    assert_eq!(lock.write_handled_record(&rec1)?, path1);

    let conflicting = HandledRecord::new(
        d1.clone(),
        ts("2026-12-15T14:15:00Z")?,
        Some(nz(2)?),
        Some(text("Different completion")?),
    );
    assert!(matches!(
        lock.write_handled_record(&conflicting),
        Err(StoreError::HandledRecordConflict { .. })
    ));
    assert_eq!(store.read_handled_record(&d1)?, Some(rec1));

    lock.write_handled_record(&rec2)?;
    assert_eq!(store.list_handled_ids()?, vec![d1.clone(), d2]);

    fs::copy(
        store.paths().handled_path(&d1),
        store.paths().handled_path(&d3),
    )?;
    assert!(matches!(
        store.read_handled_record(&d3),
        Err(StoreError::InvalidCombination { .. })
    ));

    fs::write(store.paths().state_file(), b"")?;
    assert!(matches!(
        store.load_state(),
        Err(StoreError::InvalidJson { .. })
    ));

    lock.release()?;
    Ok(())
}

#[test]
fn handled_record_readers_accept_extra_fields_and_validate_identity() -> Result<(), Box<dyn Error>>
{
    use agent_supervisor::claims::{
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

#[test]
fn staged_write_leaves_previous_state_intact_until_commit_and_cleans_up_on_abort()
-> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("staged-write")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };

    let state_v1 = sample_large_state(RunMode::Live, "2026-12-15T14:00:00Z", "v1", 5)?;
    let state_v2 = sample_large_state(RunMode::Live, "2026-12-15T14:05:00Z", "v2", 5)?;
    lock.save_state(&state_v1)?;

    let staged = lock.stage_state(&state_v2)?;
    let temp_path = staged.temp_path().to_path_buf();
    assert_eq!(temp_path.parent(), store.paths().state_file().parent());
    assert!(temp_path.exists());
    assert_eq!(store.load_state()?, Some(state_v1.clone()));

    staged.abort()?;
    assert!(!temp_path.exists());
    assert_eq!(store.load_state()?, Some(state_v1));

    let staged_commit = lock.stage_state(&state_v2)?;
    let commit_temp_path = staged_commit.temp_path().to_path_buf();
    staged_commit.commit()?;
    assert!(!commit_temp_path.exists());
    assert_eq!(store.load_state()?, Some(state_v2));

    lock.release()?;
    Ok(())
}

#[test]
fn two_concurrent_processes_second_exits_without_mutating_state() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("concurrent-lock")?;
    let store = StateStore::new(temp.path(), RunMode::Live);

    let RunLockAcquisition::Acquired(local_lock) = store.try_acquire_run_lock()? else {
        return Err("expected initial local lock".into());
    };
    assert!(matches!(
        store.try_acquire_run_lock()?,
        RunLockAcquisition::Busy
    ));
    local_lock.release()?;

    let mut child1 = spawn_helper(
        "helper_hold_lock_and_save",
        "hold_lock",
        temp.path(),
        RunMode::Live,
    )?;
    let child1_stdout = child1
        .as_mut()?
        .stdout
        .take()
        .ok_or("missing child1 stdout")?;
    let mut reader1 = BufReader::new(child1_stdout);
    let child1_pid_str = wait_for_marker(&mut reader1, "LOCKED:")?;
    let saved_by_child1 = store
        .load_state()?
        .ok_or("expected child1 to have written state.json")?;
    assert_eq!(saved_by_child1.decisions().len(), 1);

    let mut child2 = spawn_helper(
        "helper_try_concurrent_run",
        "try_run",
        temp.path(),
        RunMode::Live,
    )?;
    let output2 = child2.take()?.wait_with_output()?;
    assert!(
        output2.status.success(),
        "child2 failed: {}",
        String::from_utf8_lossy(&output2.stderr)
    );
    let stdout2 = String::from_utf8(output2.stdout)?;
    assert!(
        stdout2.contains("MARKER:BUSY"),
        "expected child2 to observe BUSY lock, got stdout:\n{stdout2}"
    );
    assert_eq!(store.load_state()?, Some(saved_by_child1));
    let lock_metadata = fs::read_to_string(store.paths().lock_file())?;
    assert_eq!(lock_metadata.trim(), format!("pid={child1_pid_str}"));

    drop(child1.as_mut()?.stdin.take());
    let status1 = child1.take()?.wait()?;
    assert!(status1.success(), "child1 exited with {status1}");

    let mut child3 = spawn_helper(
        "helper_try_concurrent_run",
        "try_run",
        temp.path(),
        RunMode::Live,
    )?;
    let output3 = child3.take()?.wait_with_output()?;
    assert!(
        output3.status.success(),
        "child3 failed: {}",
        String::from_utf8_lossy(&output3.stderr)
    );
    let stdout3 = String::from_utf8(output3.stdout)?;
    assert!(
        stdout3.contains("MARKER:ACQUIRED"),
        "expected child3 to acquire lock after release, got stdout:\n{stdout3}"
    );
    let updated = store
        .load_state()?
        .ok_or("expected child3 to persist updated state")?;
    assert!(
        updated
            .active_decision(&DecisionId::parse("concurrent-runner")?)
            .is_some()
    );

    Ok(())
}

#[test]
fn killed_process_mid_write_leaves_state_intact_and_releases_orphan_lock()
-> Result<(), Box<dyn Error>> {
    let temp_a = TempTestDir::new("kill-before-commit")?;
    let store_a = StateStore::new(temp_a.path(), RunMode::Live);
    let initial = sample_large_state(RunMode::Live, "2026-12-15T14:00:00Z", "initial", 10)?;
    {
        let RunLockAcquisition::Acquired(lock) = store_a.try_acquire_run_lock()? else {
            return Err("expected initial lock".into());
        };
        lock.save_state(&initial)?;
        lock.release()?;
    }

    let truncated_tmp = temp_a.path().join(".state.json.tmp.999999.0");
    fs::write(&truncated_tmp, b"{\"schema_version\": 1, \"mode\":")?;

    let mut staged_child = spawn_helper(
        "helper_stage_and_wait_for_kill",
        "stage_then_wait",
        temp_a.path(),
        RunMode::Live,
    )?;
    let stdout = staged_child
        .as_mut()?
        .stdout
        .take()
        .ok_or("missing staged_child stdout")?;
    let mut reader = BufReader::new(stdout);
    let staged_temp_str = wait_for_marker(&mut reader, "STAGED:")?;
    let staged_temp_path = PathBuf::from(&staged_temp_str);
    assert!(
        staged_temp_path.exists(),
        "expected staged temp file `{staged_temp_str}` to exist before kill"
    );
    assert!(!truncated_tmp.exists());

    let mut raw_child = staged_child.take()?;
    raw_child.kill()?;
    let kill_status = raw_child.wait()?;
    assert!(!kill_status.success(), "expected killed child status");

    assert_eq!(store_a.load_state()?, Some(initial));

    let RunLockAcquisition::Acquired(recovery_lock) = store_a.try_acquire_run_lock()? else {
        return Err("expected immediate recovery of orphan lock after SIGKILL".into());
    };
    assert!(
        !staged_temp_path.exists(),
        "expected stale temp file `{staged_temp_str}` to be cleaned up on lock recovery"
    );
    let recovered = sample_large_state(RunMode::Live, "2026-12-15T14:10:00Z", "recovered", 10)?;
    recovery_lock.save_state(&recovered)?;
    recovery_lock.release()?;
    assert_eq!(store_a.load_state()?, Some(recovered));

    let state_a = sample_large_state(RunMode::Live, "2026-12-15T14:20:00Z", "loop-a", 120)?;
    let state_b = sample_large_state(RunMode::Live, "2026-12-15T14:21:00Z", "loop-b", 120)?;
    for round in 0..4_u8 {
        let temp_b = TempTestDir::new(&format!("kill-loop-{round}"))?;
        let store_b = StateStore::new(temp_b.path(), RunMode::Live);

        let mut writer = spawn_helper(
            "helper_continuous_atomic_writer",
            "write_loop",
            temp_b.path(),
            RunMode::Live,
        )?;
        let writer_stdout = writer
            .as_mut()?
            .stdout
            .take()
            .ok_or("missing writer stdout")?;
        let mut writer_reader = BufReader::new(writer_stdout);
        let _ = wait_for_marker(&mut writer_reader, "WRITING")?;

        thread::sleep(Duration::from_millis(8));
        let mut raw_writer = writer.take()?;
        raw_writer.kill()?;
        let _ = raw_writer.wait()?;

        let loaded = store_b
            .load_state()?
            .ok_or("expected valid state.json after SIGKILL during write loop")?;
        assert!(
            loaded == state_a || loaded == state_b,
            "state.json after SIGKILL must equal complete state_a or state_b"
        );

        let RunLockAcquisition::Acquired(lock_after_kill) = store_b.try_acquire_run_lock()? else {
            return Err("expected orphan lock recovery after write-loop SIGKILL".into());
        };
        lock_after_kill.release()?;
    }

    Ok(())
}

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
