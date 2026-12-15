use std::{
    env,
    error::Error,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use agent_supervisor::{
    claims::{
        ActionMarker, ActionTrace, ClaimAcquisition, ClaimError, ClaimLease, ClaimNumber,
        ClaimStore, ClaimToken, Clock, DEFAULT_LEASE_DURATION, ExecutionId, GuardedActionError,
        ManualClock, MergeMethod, ReconcileOutcome, TraceProbe, add_duration, reconcile_decision,
    },
    state::{
        ActorId, CommitSha, EventId, Forge, NonEmptyText, PullRequest, PullRequestInput,
        PullRequestNumber, PullRequestState, RepositoryId, Timestamp,
    },
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunLockAcquisition,
        RunMode, StateStore,
    },
};

const HELPER_ROLE_ENV: &str = "AGENT_SUPERVISOR_CLAIMS_TEST_ROLE";
const HELPER_ROOT_ENV: &str = "AGENT_SUPERVISOR_CLAIMS_TEST_ROOT";
const HELPER_DECISION_ENV: &str = "AGENT_SUPERVISOR_CLAIMS_TEST_DECISION";
const HELPER_EXEC_ENV: &str = "AGENT_SUPERVISOR_CLAIMS_TEST_EXEC";
const HELPER_TS_ENV: &str = "AGENT_SUPERVISOR_CLAIMS_TEST_TS";

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = env::temp_dir().join(format!("agent-supervisor-claims-{label}-{pid}-{seq}"));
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

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn text(raw: &str) -> Result<NonEmptyText, Box<dyn Error>> {
    Ok(NonEmptyText::parse(raw)?)
}

fn sample_event(suffix: &str) -> Result<EventId, Box<dyn Error>> {
    Ok(format!("github:SebastienElet/agent-supervisor#9:comment={suffix}").parse()?)
}

fn sample_sent_state(
    mode: RunMode,
    decision_id: &str,
    created_at: &str,
    sent_at: &str,
) -> Result<(MachineState, DecisionId), Box<dyn Error>> {
    let id = DecisionId::parse(decision_id)?;
    let mut state = MachineState::empty(mode, ts(created_at)?);
    let decision = DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("handle_pr")?,
        vec![sample_event("IC_9")?],
        text("Merge approved pull request")?,
        ts(created_at)?,
    )?;
    state.insert_pending_decision(decision)?;
    state.mark_decision_sent(&id, ts(sent_at)?)?;
    Ok((state, id))
}

fn sample_pr(state: PullRequestState, head_sha: &str) -> Result<PullRequest, Box<dyn Error>> {
    Ok(PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse("SebastienElet/agent-supervisor")?,
        number: PullRequestNumber::new(42)?,
        title: text("feat(claims): exclusive leases")?,
        state,
        is_draft: false,
        head_sha: CommitSha::parse(head_sha)?,
        author: ActorId::parse("SebastienElet")?,
        updated_at: ts("2026-12-15T10:15:00Z")?,
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?)
}

struct StubProbe {
    calls: AtomicUsize,
    behavior: StubProbeBehavior,
}

enum StubProbeBehavior {
    Traces(Vec<ActionTrace>),
    Fail(&'static str),
}

impl StubProbe {
    const fn empty() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            behavior: StubProbeBehavior::Traces(Vec::new()),
        }
    }

    const fn with_traces(traces: Vec<ActionTrace>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            behavior: StubProbeBehavior::Traces(traces),
        }
    }

    const fn failing(message: &'static str) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            behavior: StubProbeBehavior::Fail(message),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl TraceProbe for StubProbe {
    fn find_traces(
        &self,
        decision: &DecisionRecord,
        _expired_lease: &ClaimLease,
    ) -> Result<Vec<ActionTrace>, ClaimError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.behavior {
            StubProbeBehavior::Traces(traces) => Ok(traces.clone()),
            StubProbeBehavior::Fail(msg) => Err(ClaimError::TraceProbeFailed {
                decision_id: decision.id().clone(),
                detail: (*msg).to_owned(),
            }),
        }
    }
}

#[test]
fn simulated_clock_adds_20_minute_lease_across_calendar_and_nanosecond_boundaries()
-> Result<(), Box<dyn Error>> {
    assert_eq!(DEFAULT_LEASE_DURATION, Duration::from_mins(20));

    let base = ts("2026-12-15T10:00:00Z")?;
    assert_eq!(
        add_duration(&base, DEFAULT_LEASE_DURATION)?.as_str(),
        "2026-12-15T10:20:00Z"
    );

    let leap = ts("2024-02-28T23:50:00Z")?;
    assert_eq!(
        add_duration(&leap, DEFAULT_LEASE_DURATION)?.as_str(),
        "2024-02-29T00:10:00Z"
    );

    let non_leap = ts("2026-02-28T23:50:00Z")?;
    assert_eq!(
        add_duration(&non_leap, DEFAULT_LEASE_DURATION)?.as_str(),
        "2026-03-01T00:10:00Z"
    );

    let year_end = ts("2026-12-31T23:59:59.75Z")?;
    assert_eq!(
        add_duration(&year_end, Duration::from_millis(500))?.as_str(),
        "2027-01-01T00:00:00.25Z"
    );

    let clock = ManualClock::new(base);
    let advanced = clock.advance(DEFAULT_LEASE_DURATION)?;
    assert_eq!(advanced.as_str(), "2026-12-15T10:20:00Z");
    assert_eq!(clock.now()?.as_str(), "2026-12-15T10:20:00Z");
    Ok(())
}

#[test]
fn exclusive_claim_creates_20_minute_lease_file_and_rejects_second_claimant()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("exclusive")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let decision_id = DecisionId::parse("dec-exclusive-1")?;
    let exec_1 = ExecutionId::parse("exec-alpha")?;
    let exec_2 = ExecutionId::parse("exec-beta")?;

    let first = claims.try_acquire(&decision_id, ClaimNumber::first(), &exec_1, &clock)?;
    let ClaimAcquisition::Acquired(lease) = first else {
        return Err(format!("expected Acquired, got {first:?}").into());
    };
    assert_eq!(lease.decision_id(), &decision_id);
    assert_eq!(lease.claim_number().get(), 1);
    assert_eq!(lease.execution_id(), &exec_1);
    assert_eq!(lease.claimed_at().as_str(), "2026-12-15T10:00:00Z");
    assert_eq!(lease.expires_at().as_str(), "2026-12-15T10:20:00Z");

    let claim_path = store.paths().claim_path(&decision_id);
    assert!(claim_path.is_file());
    let persisted = claims.read_lease(&decision_id)?;
    assert_eq!(persisted.as_ref(), Some(&lease));

    let entries: Vec<String> = fs::read_dir(store.paths().claims_dir())?
        .map(|res| res.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    assert!(
        !entries.iter().any(|name| name.starts_with(".claim.tmp.")),
        "unexpected temp files remained: {entries:?}"
    );
    assert_eq!(claims.list_claim_ids()?, vec![decision_id.clone()]);

    clock.advance(Duration::from_secs(30))?;
    let second = claims.try_acquire(&decision_id, ClaimNumber::first(), &exec_2, &clock)?;
    let ClaimAcquisition::AlreadyClaimed {
        existing,
        is_expired,
    } = second
    else {
        return Err(format!("expected AlreadyClaimed, got {second:?}").into());
    };
    assert_eq!(existing, lease);
    assert!(!is_expired);
    assert_eq!(claims.read_lease(&decision_id)?.as_ref(), Some(&lease));

    let dry_store = StateStore::new(dir.path(), RunMode::DryRun);
    let dry_claims = ClaimStore::from_store(&dry_store);
    assert!(dry_claims.read_lease(&decision_id)?.is_none());
    let dry_acq = dry_claims.try_acquire(
        &decision_id,
        ClaimNumber::first(),
        &ExecutionId::parse("exec-dry")?,
        &clock,
    )?;
    assert!(matches!(dry_acq, ClaimAcquisition::Acquired(_)));
    assert_eq!(claims.read_lease(&decision_id)?.as_ref(), Some(&lease));
    Ok(())
}

#[test]
fn concurrent_threads_racing_to_acquire_produce_exactly_one_winner() -> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("concurrent-threads")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = Arc::new(ClaimStore::from_store(&store));
    let clock = Arc::new(ManualClock::new(ts("2026-12-15T10:00:00Z")?));
    let decision_id = DecisionId::parse("dec-race-threads")?;

    let worker_count: usize = 8;
    let barrier = Arc::new(Barrier::new(worker_count));
    let mut handles = Vec::with_capacity(worker_count);

    for idx in 0..worker_count {
        let claims = Arc::clone(&claims);
        let clock = Arc::clone(&clock);
        let barrier = Arc::clone(&barrier);
        let decision_id = decision_id.clone();
        handles.push(thread::spawn(
            move || -> Result<ClaimAcquisition, String> {
                let exec_id =
                    ExecutionId::parse(format!("worker-{idx}")).map_err(|e| e.to_string())?;
                barrier.wait();
                claims
                    .try_acquire(&decision_id, ClaimNumber::first(), &exec_id, clock.as_ref())
                    .map_err(|e| e.to_string())
            },
        ));
    }

    let mut winners = Vec::new();
    let mut losers = Vec::new();
    for handle in handles {
        let outcome = handle
            .join()
            .map_err(|_| "worker thread panicked")?
            .map_err(|msg| format!("worker failed: {msg}"))?;
        match outcome {
            ClaimAcquisition::Acquired(lease) => winners.push(lease),
            ClaimAcquisition::AlreadyClaimed { existing, .. } => losers.push(existing),
            ClaimAcquisition::AlreadyHandled(_) => {
                return Err("unexpected AlreadyHandled during race".into());
            }
        }
    }

    assert_eq!(
        winners.len(),
        1,
        "exactly one thread must acquire the lease"
    );
    assert_eq!(losers.len(), worker_count - 1);
    let Some(winning_lease) = winners.first() else {
        return Err("missing winning lease".into());
    };
    for seen in &losers {
        assert_eq!(seen, winning_lease);
    }
    assert_eq!(
        claims.read_lease(&decision_id)?.as_ref(),
        Some(winning_lease)
    );
    Ok(())
}

#[test]
fn helper_process_acquire_claim() -> Result<(), Box<dyn Error>> {
    let Ok(role) = env::var(HELPER_ROLE_ENV) else {
        return Ok(());
    };
    if role != "acquire" {
        return Ok(());
    }
    let root = PathBuf::from(env::var(HELPER_ROOT_ENV)?);
    let decision_id = DecisionId::parse(env::var(HELPER_DECISION_ENV)?)?;
    let exec_id = ExecutionId::parse(env::var(HELPER_EXEC_ENV)?)?;
    let now = ts(&env::var(HELPER_TS_ENV)?)?;

    let store = StateStore::new(root, RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(now);

    let outcome = claims.try_acquire(&decision_id, ClaimNumber::first(), &exec_id, &clock)?;
    let mut out = io::stdout().lock();
    match outcome {
        ClaimAcquisition::Acquired(lease) => {
            writeln!(out, "OUTCOME:ACQUIRED:{}", lease.execution_id())?;
        }
        ClaimAcquisition::AlreadyClaimed { existing, .. } => {
            writeln!(out, "OUTCOME:CLAIMED:{}", existing.execution_id())?;
        }
        ClaimAcquisition::AlreadyHandled(_) => {
            writeln!(out, "OUTCOME:HANDLED")?;
        }
    }
    out.flush()?;
    Ok(())
}

#[test]
fn concurrent_os_processes_racing_to_acquire_produce_exactly_one_winner()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("concurrent-procs")?;
    let exe = env::current_exe()?;
    let decision_id = "dec-race-procs";
    let now = "2026-12-15T10:00:00Z";
    let proc_count: usize = 6;

    let mut children = Vec::with_capacity(proc_count);
    for idx in 0..proc_count {
        let child = Command::new(&exe)
            .arg("--exact")
            .arg("helper_process_acquire_claim")
            .arg("--nocapture")
            .env(HELPER_ROLE_ENV, "acquire")
            .env(HELPER_ROOT_ENV, dir.path())
            .env(HELPER_DECISION_ENV, decision_id)
            .env(HELPER_EXEC_ENV, format!("proc-{idx}"))
            .env(HELPER_TS_ENV, now)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        children.push(child);
    }

    let mut acquired_by = Vec::new();
    let mut claimed_seen = Vec::new();
    for child in children {
        let output = child.wait_with_output()?;
        assert!(
            output.status.success(),
            "helper failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout)?;
        let line = stdout
            .lines()
            .find(|l| l.starts_with("OUTCOME:"))
            .ok_or_else(|| format!("missing OUTCOME line in helper stdout:\n{stdout}"))?;
        if let Some(winner) = line.strip_prefix("OUTCOME:ACQUIRED:") {
            acquired_by.push(winner.to_owned());
        } else if let Some(seen) = line.strip_prefix("OUTCOME:CLAIMED:") {
            claimed_seen.push(seen.to_owned());
        } else {
            return Err(format!("unexpected helper outcome: {line}").into());
        }
    }

    assert_eq!(acquired_by.len(), 1, "exactly one OS process must acquire");
    assert_eq!(claimed_seen.len(), proc_count - 1);
    let Some(winner) = acquired_by.first() else {
        return Err("missing winning process".into());
    };
    for seen in &claimed_seen {
        assert_eq!(seen, winner);
    }
    let store = StateStore::new(dir.path(), RunMode::Live);
    let persisted = ClaimStore::from_store(&store)
        .read_lease(&DecisionId::parse(decision_id)?)?
        .ok_or("expected lease file on disk")?;
    assert_eq!(persisted.execution_id().as_str(), winner);
    Ok(())
}

#[test]
fn valid_lease_is_never_resent_and_renewal_extends_protection_past_30_minutes()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("valid-and-renew")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-valid-lease",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease) =
        claims.try_acquire_for_decision(decision, &ExecutionId::parse("exec-long")?, &clock)?
    else {
        return Err("expected lease acquisition".into());
    };
    let token = lease.token();

    clock.advance(Duration::from_secs(1_199))?;
    let probe = StubProbe::empty();
    let outcome = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert!(!outcome.allows_dispatch());
    assert_eq!(probe.call_count(), 0);
    assert_eq!(
        outcome,
        ReconcileOutcome::ActiveLease {
            lease: lease.clone(),
            synced_to_claimed: true,
        }
    );
    let synced = state
        .active_decision(&id)
        .ok_or("missing active decision")?;
    assert_eq!(synced.status(), DecisionStatus::Claimed);
    assert_eq!(
        synced.last_claim_number().map(std::num::NonZeroU64::get),
        Some(1)
    );

    let renewed = claims.renew_lease(&token, &clock)?;
    assert_eq!(renewed.claim_number(), lease.claim_number());
    assert_eq!(renewed.claimed_at(), lease.claimed_at());
    assert_eq!(renewed.expires_at().as_str(), "2026-12-15T10:39:59Z");

    clock.set(ts("2026-12-15T10:35:00Z")?)?;
    let outcome_after_35m = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert!(!outcome_after_35m.allows_dispatch());
    assert_eq!(probe.call_count(), 0);
    assert_eq!(
        outcome_after_35m,
        ReconcileOutcome::ActiveLease {
            lease: renewed,
            synced_to_claimed: false,
        }
    );
    Ok(())
}

type TraceBuilder = fn(&DecisionId, ClaimNumber) -> Result<ActionTrace, Box<dyn Error>>;

fn assert_expired_lease_with_trace_marks_handled(
    raw_id: &str,
    make_trace: TraceBuilder,
) -> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new(raw_id)?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        raw_id,
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease) = claims.try_acquire_for_decision(
        decision,
        &ExecutionId::parse("exec-crashed-after-action")?,
        &clock,
    )?
    else {
        return Err("expected lease".into());
    };

    clock.advance(DEFAULT_LEASE_DURATION)?;
    let trace = make_trace(&id, lease.claim_number())?;
    let probe = StubProbe::with_traces(vec![trace.clone()]);
    let outcome = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(probe.call_count(), 1);
    assert!(!outcome.allows_dispatch());
    let ReconcileOutcome::RecoveredHandledFromTraces {
        expired_lease,
        traces,
        record,
    } = outcome
    else {
        return Err(format!("expected RecoveredHandledFromTraces, got {outcome:?}").into());
    };
    assert_eq!(expired_lease, lease);
    assert_eq!(traces, vec![trace]);
    assert_eq!(record.decision_id(), &id);
    assert_eq!(
        record.claim_number().map(std::num::NonZeroU64::get),
        Some(1)
    );

    assert!(state.active_decision(&id).is_none());
    let archived = state
        .historical_decision(&id)
        .ok_or("expected archived decision")?;
    assert_eq!(archived.status(), DecisionStatus::Handled);
    assert!(store.read_handled_record(&id)?.is_some());
    assert!(claims.read_lease(&id)?.is_none());

    let reloaded = store.load_state()?.ok_or("missing persisted state")?;
    assert_eq!(
        reloaded
            .historical_decision(&id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );

    let retry = claims.try_acquire(
        &id,
        ClaimNumber::new(2)?,
        &ExecutionId::parse("exec-late")?,
        &clock,
    )?;
    assert!(matches!(retry, ClaimAcquisition::AlreadyHandled(_)));
    Ok(())
}

#[test]
fn expired_lease_with_workspace_comment_or_merged_pr_trace_marks_handled_without_repeating()
-> Result<(), Box<dyn Error>> {
    fn workspace_trace(
        id: &DecisionId,
        claim_no: ClaimNumber,
    ) -> Result<ActionTrace, Box<dyn Error>> {
        let marker = ActionMarker::new(id.clone(), claim_no);
        let label = format!("herdr-ws [{}]", marker.render_token());
        ActionTrace::detect_workspace(text("ws-01")?, &label, id)
            .ok_or_else(|| "expected workspace trace".into())
    }

    fn comment_trace(
        id: &DecisionId,
        claim_no: ClaimNumber,
    ) -> Result<ActionTrace, Box<dyn Error>> {
        let marker = ActionMarker::new(id.clone(), claim_no);
        let body = marker.append_to_comment("Relaunched agent on branch.");
        ActionTrace::detect_comment(
            text("SebastienElet/agent-supervisor#42")?,
            text("IC_kwDO123")?,
            &body,
            id,
        )
        .ok_or_else(|| "expected comment trace".into())
    }

    fn merged_pr_trace(
        id: &DecisionId,
        claim_no: ClaimNumber,
    ) -> Result<ActionTrace, Box<dyn Error>> {
        let sha = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
        let pr = sample_pr(PullRequestState::Merged, sha)?;
        let expected = CommitSha::parse(sha)?;
        let marker = ActionMarker::new(id.clone(), claim_no);
        ActionTrace::detect_merged_pr(&pr, Some(&expected), Some(marker))
            .ok_or_else(|| "expected merged PR trace".into())
    }

    assert_expired_lease_with_trace_marks_handled("dec-trace-workspace", workspace_trace)?;
    assert_expired_lease_with_trace_marks_handled("dec-trace-comment", comment_trace)?;
    assert_expired_lease_with_trace_marks_handled("dec-trace-merged-pr", merged_pr_trace)?;
    Ok(())
}

#[test]
fn expired_lease_without_traces_requeues_pending_and_next_claim_has_higher_number()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("expired-no-traces")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-requeue-1",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_1) =
        claims.try_acquire_for_decision(decision, &ExecutionId::parse("exec-1")?, &clock)?
    else {
        return Err("expected claim #1".into());
    };
    assert_eq!(lease_1.claim_number().get(), 1);

    clock.advance(DEFAULT_LEASE_DURATION)?;
    let probe = StubProbe::empty();
    let outcome = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(probe.call_count(), 1);
    assert!(outcome.allows_dispatch());
    assert_eq!(
        outcome,
        ReconcileOutcome::RequeuedPending {
            expired_lease: lease_1,
            next_claim_number: ClaimNumber::new(2)?,
        }
    );
    assert!(claims.read_lease(&id)?.is_none());
    let requeued = state
        .active_decision(&id)
        .ok_or("missing active decision")?;
    assert_eq!(requeued.status(), DecisionStatus::Pending);
    assert_eq!(
        requeued.last_claim_number().map(std::num::NonZeroU64::get),
        Some(1)
    );

    clock.advance(Duration::from_secs(60))?;
    state.mark_decision_sent(&id, clock.now()?)?;
    lock.save_state(&state)?;

    let decision_2 = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_2) =
        claims.try_acquire_for_decision(decision_2, &ExecutionId::parse("exec-2")?, &clock)?
    else {
        return Err("expected claim #2".into());
    };
    assert_eq!(lease_2.claim_number().get(), 2);
    assert_eq!(lease_2.claimed_at().as_str(), "2026-12-15T10:21:00Z");
    assert_eq!(lease_2.expires_at().as_str(), "2026-12-15T10:41:00Z");

    clock.advance(DEFAULT_LEASE_DURATION)?;
    let outcome_2 = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(
        outcome_2,
        ReconcileOutcome::RequeuedPending {
            expired_lease: lease_2,
            next_claim_number: ClaimNumber::new(3)?,
        }
    );
    clock.advance(Duration::from_secs(60))?;
    state.mark_decision_sent(&id, clock.now()?)?;
    lock.save_state(&state)?;

    let decision_3 = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_3) =
        claims.try_acquire_for_decision(decision_3, &ExecutionId::parse("exec-3")?, &clock)?
    else {
        return Err("expected claim #3".into());
    };
    assert_eq!(lease_3.claim_number().get(), 3);
    Ok(())
}

fn assert_guarded_refused(
    claims: &ClaimStore,
    token: &ClaimToken,
    clock: &ManualClock,
    side_effects: &AtomicUsize,
) -> Result<ClaimError, Box<dyn Error>> {
    let before = side_effects.load(Ordering::SeqCst);
    let result: Result<(), GuardedActionError<&str>> = claims.execute_guarded(token, clock, |_| {
        side_effects.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    assert_eq!(side_effects.load(Ordering::SeqCst), before);
    match result {
        Err(GuardedActionError::Claim(err)) => Ok(err),
        Ok(()) => Err("expected guarded action refusal, but action ran".into()),
        Err(GuardedActionError::Action(msg)) => {
            Err(format!("unexpected action error: {msg}").into())
        }
    }
}

#[test]
fn stale_claim_number_execution_is_refused_and_cannot_act_renew_complete_or_release()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("stale-refused")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-stale-guard",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision_1 = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_1) =
        claims.try_acquire_for_decision(decision_1, &ExecutionId::parse("exec-slow-1")?, &clock)?
    else {
        return Err("expected claim #1".into());
    };
    let token_1 = lease_1.token();
    let side_effects = AtomicUsize::new(0);

    clock.advance(DEFAULT_LEASE_DURATION)?;
    assert!(matches!(
        assert_guarded_refused(&claims, &token_1, &clock, &side_effects)?,
        ClaimError::LeaseExpired { .. }
    ));

    let _ = reconcile_decision(&lock, &mut state, &id, &clock, &StubProbe::empty())?;
    assert!(matches!(
        assert_guarded_refused(&claims, &token_1, &clock, &side_effects)?,
        ClaimError::LeaseNotFound { .. }
    ));

    clock.advance(Duration::from_secs(30))?;
    state.mark_decision_sent(&id, clock.now()?)?;
    lock.save_state(&state)?;
    let decision_2 = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease_2) = claims.try_acquire_for_decision(
        decision_2,
        &ExecutionId::parse("exec-fresh-2")?,
        &clock,
    )?
    else {
        return Err("expected claim #2".into());
    };
    let token_2 = lease_2.token();

    let ClaimError::StaleClaimNumber {
        active, presented, ..
    } = assert_guarded_refused(&claims, &token_1, &clock, &side_effects)?
    else {
        return Err("expected StaleClaimNumber".into());
    };
    assert_eq!(active.get(), 2);
    assert_eq!(presented.get(), 1);

    assert!(matches!(
        claims.renew_lease(&token_1, &clock),
        Err(ClaimError::StaleClaimNumber { .. })
    ));
    assert!(matches!(
        claims.complete_lease(&token_1, Some(text("stale")?), &clock),
        Err(ClaimError::StaleClaimNumber { .. })
    ));
    assert!(matches!(
        claims.release_lease(&token_1),
        Err(ClaimError::StaleClaimNumber { .. })
    ));
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease_2));
    assert!(store.read_handled_record(&id)?.is_none());

    let impostor = ClaimToken::new(
        id.clone(),
        ClaimNumber::new(2)?,
        ExecutionId::parse("exec-impostor")?,
    );
    assert!(matches!(
        assert_guarded_refused(&claims, &impostor, &clock, &side_effects)?,
        ClaimError::ExecutionMismatch { .. }
    ));

    let marker =
        claims.execute_guarded(&token_2, &clock, |authorized| -> Result<_, io::Error> {
            side_effects.fetch_add(1, Ordering::SeqCst);
            Ok(authorized.marker())
        })?;
    assert_eq!(side_effects.load(Ordering::SeqCst), 1);
    assert_eq!(marker.decision_id(), &id);
    assert_eq!(marker.claim_number().get(), 2);

    let handled = claims.complete_lease(&token_2, Some(text("PR merged cleanly")?), &clock)?;
    assert_eq!(
        handled.claim_number().map(std::num::NonZeroU64::get),
        Some(2)
    );
    assert!(claims.read_lease(&id)?.is_none());

    assert!(matches!(
        assert_guarded_refused(&claims, &token_2, &clock, &side_effects)?,
        ClaimError::AlreadyHandled { .. }
    ));
    Ok(())
}

#[test]
fn inconclusive_or_mismatched_trace_probe_fails_closed_without_requeue_or_lease_loss()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("probe-fail-closed")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-probe-error",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease) = claims.try_acquire_for_decision(
        decision,
        &ExecutionId::parse("exec-probe-test")?,
        &clock,
    )?
    else {
        return Err("expected lease".into());
    };

    clock.advance(DEFAULT_LEASE_DURATION)?;

    let failing_probe = StubProbe::failing("github API timeout");
    let err = reconcile_decision(&lock, &mut state, &id, &clock, &failing_probe);
    assert!(matches!(err, Err(ClaimError::TraceProbeFailed { .. })));
    assert_eq!(
        state.active_decision(&id).map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease));
    assert!(store.read_handled_record(&id)?.is_none());

    let wrong_trace = ActionTrace::MarkedWorkspace {
        workspace_id: text("ws-other")?,
        marker: ActionMarker::new(DecisionId::parse("dec-other")?, ClaimNumber::first()),
    };
    let bad_probe = StubProbe::with_traces(vec![wrong_trace]);
    let err_bad = reconcile_decision(&lock, &mut state, &id, &clock, &bad_probe);
    assert!(matches!(err_bad, Err(ClaimError::InvalidTrace { .. })));
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease));
    assert!(store.read_handled_record(&id)?.is_none());
    Ok(())
}

#[test]
fn authorized_actions_embed_decision_and_claim_markers_and_match_head_commit()
-> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("action-markers")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let id = DecisionId::parse("dec-merge-42")?;
    let ClaimAcquisition::Acquired(lease) = claims.try_acquire(
        &id,
        ClaimNumber::new(3)?,
        &ExecutionId::parse("exec-merge")?,
        &clock,
    )?
    else {
        return Err("expected lease".into());
    };
    let token = lease.token();

    let sha = CommitSha::parse("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef")?;
    let repo = RepositoryId::parse("SebastienElet/agent-supervisor")?;
    let pr = PullRequestNumber::new(42)?;

    let (ws_tag, comment_body, gh_args) = claims
        .execute_guarded(&token, &clock, |auth| -> Result<_, Box<dyn Error>> {
            let ws_tag = auth.workspace_marker();
            let comment_body = auth.mark_comment("Approved and queued for merge.");
            let merge = auth.pr_merge_command(
                repo.clone(),
                pr,
                sha.clone(),
                Some(MergeMethod::Squash),
                Some("Merging verified PR"),
            );
            Ok((ws_tag, comment_body, merge.gh_args()))
        })
        .map_err(|e| e.to_string())?;

    assert_eq!(ws_tag, "agent-supervisor:decision=dec-merge-42;claim=3");
    assert_eq!(
        ActionMarker::parse_token(&ws_tag)?,
        ActionMarker::new(id.clone(), ClaimNumber::new(3)?)
    );
    assert_eq!(
        comment_body,
        "Approved and queued for merge.\n\n<!-- agent-supervisor:decision=dec-merge-42;claim=3 -->"
    );
    assert_eq!(
        lease.marker().append_to_comment(&comment_body),
        comment_body
    );

    let noisy = "prefixagent-supervisor:decision=dec-1;claim=1 \
                 agent-supervisor:decision=dec-1;claim=0 \
                 agent-supervisor:decision=dec-1;claim=2abc \
                 <!-- agent-supervisor:decision=dec-merge-42;claim=3 -->";
    assert_eq!(
        ActionMarker::find_in_text(noisy),
        vec![ActionMarker::new(id, ClaimNumber::new(3)?)]
    );

    assert_eq!(
        gh_args,
        vec![
            "pr",
            "merge",
            "42",
            "--repo",
            "SebastienElet/agent-supervisor",
            "--match-head-commit",
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            "--squash",
            "--body",
            "Merging verified PR\n\n<!-- agent-supervisor:decision=dec-merge-42;claim=3 -->",
        ]
    );
    Ok(())
}

#[test]
fn validation_and_corrupt_lease_files_are_rejected_strictly() -> Result<(), Box<dyn Error>> {
    assert!(ClaimNumber::new(0).is_err());
    assert!(matches!(
        ClaimNumber::new(u64::MAX)?.next(),
        Err(ClaimError::ClaimNumberOverflow { .. })
    ));

    for valid in ["exec-1", "RUN_2026.01", "a", "01JABC-xyz_9"] {
        assert_eq!(ExecutionId::parse(valid)?.as_str(), valid);
    }
    for invalid in [
        "",
        ".hidden",
        "..",
        "a..b",
        "dir/file",
        "-dash",
        "with space",
        "line\nbreak",
    ] {
        assert!(
            ExecutionId::parse(invalid).is_err(),
            "expected ExecutionId `{invalid}` to be rejected"
        );
    }

    let dir = TempTestDir::new("corrupt-leases")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let id = DecisionId::parse("dec-corrupt")?;
    assert!(matches!(
        claims.try_acquire_with_ttl(
            &id,
            ClaimNumber::first(),
            &ExecutionId::parse("exec-1")?,
            Duration::ZERO,
            &clock,
        ),
        Err(ClaimError::InvalidField { field: "ttl", .. })
    ));

    store.ensure_layout()?;
    let claim_path = store.paths().claim_path(&id);

    for bad_json in [
        r#"{"decision_id":"dec-corrupt","claim_number":0,"execution_id":"exec-1","claimed_at":"2026-12-15T10:00:00Z","expires_at":"2026-12-15T10:20:00Z"}"#,
        r#"{"decision_id":"dec-corrupt","claim_number":1,"execution_id":"exec-1","claimed_at":"2026-12-15T10:20:00Z","expires_at":"2026-12-15T10:20:00Z"}"#,
        r#"{"decision_id":"dec-corrupt","claim_number":1,"execution_id":"exec-1","claimed_at":"2026-12-15T10:00:00Z","expires_at":"2026-12-15T10:20:00Z","extra":true}"#,
        "{not valid json",
    ] {
        fs::write(&claim_path, bad_json)?;
        assert!(
            matches!(claims.read_lease(&id), Err(ClaimError::InvalidJson { .. })),
            "expected invalid JSON rejection for: {bad_json}"
        );
    }

    fs::write(
        &claim_path,
        r#"{"decision_id":"dec-other","claim_number":1,"execution_id":"exec-1","claimed_at":"2026-12-15T10:00:00Z","expires_at":"2026-12-15T10:20:00Z"}"#,
    )?;
    assert!(matches!(
        claims.read_lease(&id),
        Err(ClaimError::LeaseIntegrityMismatch { .. })
    ));

    let sha = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
    let other_sha = CommitSha::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")?;
    let open_pr = sample_pr(PullRequestState::Open, sha)?;
    assert!(ActionTrace::detect_merged_pr(&open_pr, None, None).is_none());
    let merged_pr = sample_pr(PullRequestState::Merged, sha)?;
    assert!(ActionTrace::detect_merged_pr(&merged_pr, Some(&other_sha), None).is_none());
    assert!(ActionTrace::detect_merged_pr(&merged_pr, None, None).is_some());

    let _now = agent_supervisor::claims::SystemClock.now()?;
    Ok(())
}

#[test]
fn completion_archives_decision_without_calling_trace_probe() -> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("complete-archive")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-complete-crash",
        "2026-12-15T09:58:00Z",
        "2026-12-15T09:59:00Z",
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    lock.save_state(&state)?;

    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease) =
        claims.try_acquire_for_decision(decision, &ExecutionId::parse("exec-worker")?, &clock)?
    else {
        return Err("expected lease".into());
    };
    let token = lease.token();

    clock.advance(Duration::from_mins(1))?;
    let handled_record =
        claims.complete_lease(&token, Some(text("Comment posted and verified")?), &clock)?;
    assert!(claims.read_lease(&id)?.is_none());

    let probe = StubProbe::failing("probe must not be called when handled record exists");
    let outcome = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(probe.call_count(), 0);
    assert!(!outcome.allows_dispatch());
    assert_eq!(
        outcome,
        ReconcileOutcome::CompletedFromHandledRecord {
            record: handled_record,
            released_lease: false,
        }
    );
    assert_eq!(
        state.historical_decision(&id).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );

    let terminal_again = reconcile_decision(&lock, &mut state, &id, &clock, &probe)?;
    assert_eq!(
        terminal_again,
        ReconcileOutcome::AlreadyTerminal {
            status: DecisionStatus::Handled,
        }
    );
    Ok(())
}

#[test]
fn expired_holder_clock_regression_and_mode_mismatch_are_refused() -> Result<(), Box<dyn Error>> {
    let dir = TempTestDir::new("expired-boundaries")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let clock = ManualClock::new(ts("2026-12-15T11:02:00Z")?);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock".into());
    };
    let (mut state, id) = sample_sent_state(
        RunMode::Live,
        "dec-expired-holder",
        "2026-12-15T11:00:00Z",
        "2026-12-15T11:01:00Z",
    )?;
    let decision = state.active_decision(&id).ok_or("missing decision")?;
    let ClaimAcquisition::Acquired(lease) =
        claims.try_acquire_for_decision(decision, &ExecutionId::parse("exec-worker-2")?, &clock)?
    else {
        return Err("expected lease".into());
    };
    let token = lease.token();

    clock.advance(DEFAULT_LEASE_DURATION)?;
    assert!(matches!(
        claims.renew_lease(&token, &clock),
        Err(ClaimError::LeaseExpired { .. })
    ));
    assert!(matches!(
        claims.complete_lease(&token, Some(text("too late")?), &clock),
        Err(ClaimError::LeaseExpired { .. })
    ));
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease));
    assert!(store.read_handled_record(&id)?.is_none());

    let future_trace = ActionTrace::MarkedWorkspace {
        workspace_id: text("ws-future")?,
        marker: ActionMarker::new(id.clone(), ClaimNumber::new(9)?),
    };
    let future_probe = StubProbe::with_traces(vec![future_trace]);
    assert!(matches!(
        reconcile_decision(&lock, &mut state, &id, &clock, &future_probe),
        Err(ClaimError::InvalidTrace { .. })
    ));
    assert_eq!(claims.read_lease(&id)?.as_ref(), Some(&lease));

    let earlier_clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);
    assert!(matches!(
        reconcile_decision(&lock, &mut state, &id, &earlier_clock, &StubProbe::empty()),
        Err(ClaimError::ClockRegression { .. })
    ));

    let mut dry_state = MachineState::empty(RunMode::DryRun, ts("2026-12-15T11:00:00Z")?);
    assert!(matches!(
        reconcile_decision(&lock, &mut dry_state, &id, &clock, &StubProbe::empty()),
        Err(ClaimError::Store(
            agent_supervisor::store::StoreError::ModeMismatch { .. }
        ))
    ));
    Ok(())
}
