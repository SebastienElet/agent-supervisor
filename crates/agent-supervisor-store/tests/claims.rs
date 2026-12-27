use agent_supervisor_domain::{
    ActorId, CommitSha, EventId, Forge, NonEmptyText, PullRequest, PullRequestInput,
    PullRequestNumber, PullRequestState, RepositoryId, Timestamp,
};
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

use agent_supervisor_store::{
    claims::{
        ActionMarker, ActionTrace, ClaimAcquisition, ClaimError, ClaimLease, ClaimNumber,
        ClaimStore, ClaimToken, Clock, DEFAULT_LEASE_DURATION, ExecutionId, GuardedActionError,
        ManualClock, MergeMethod, ReconcileOutcome, TraceProbe, add_duration, reconcile_decision,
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
        source_branch: None,
        destination_branch: None,
        state,
        is_draft: false,
        head_sha: CommitSha::parse(head_sha)?,
        author: ActorId::parse("SebastienElet")?,
        updated_at: ts("2026-12-15T10:15:00Z")?,
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        requested_reviewers: None,
        review_viewer: None,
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
fn acquire_racing_with_completion_returns_already_handled_without_orphan_lease()
-> Result<(), Box<dyn Error>> {
    struct CompletingRaceClock {
        now: Timestamp,
        claims: ClaimStore,
        decision_id: DecisionId,
        completed: std::sync::atomic::AtomicBool,
    }

    impl Clock for CompletingRaceClock {
        fn now(&self) -> Result<Timestamp, ClaimError> {
            if !self.completed.swap(true, Ordering::SeqCst) {
                let winner_clock = ManualClock::new(self.now.clone());
                let winner_exec = ExecutionId::parse("winner-exec")?;
                let ClaimAcquisition::Acquired(lease) = self.claims.try_acquire(
                    &self.decision_id,
                    ClaimNumber::first(),
                    &winner_exec,
                    &winner_clock,
                )?
                else {
                    return Err(ClaimError::InvalidCombination {
                        reason: "expected winner to acquire lease during race",
                    });
                };
                self.claims
                    .complete_lease(&lease.token(), None, &winner_clock)?;
            }
            Ok(self.now.clone())
        }
    }

    let dir = TempTestDir::new("acquire-racing-complete")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let decision_id = DecisionId::parse("dec-race-handled")?;
    let clock = CompletingRaceClock {
        now: ts("2026-12-15T10:00:00Z")?,
        claims: claims.clone(),
        decision_id: decision_id.clone(),
        completed: std::sync::atomic::AtomicBool::new(false),
    };

    let outcome = claims.try_acquire(
        &decision_id,
        ClaimNumber::first(),
        &ExecutionId::parse("loser-exec")?,
        &clock,
    )?;
    assert!(
        matches!(outcome, ClaimAcquisition::AlreadyHandled(_)),
        "expected AlreadyHandled when a concurrent consumer completed the decision, got {outcome:?}"
    );
    assert!(claims.read_lease(&decision_id)?.is_none());
    assert!(store.read_handled_record(&decision_id)?.is_some());
    Ok(())
}

#[test]
fn concurrent_acquire_and_complete_never_reacquires_handled_decision() -> Result<(), Box<dyn Error>>
{
    let dir = TempTestDir::new("concurrent-acquire-complete")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let claims = Arc::new(ClaimStore::from_store(&store));
    let clock = Arc::new(ManualClock::new(ts("2026-12-15T10:00:00Z")?));

    let worker_count: usize = 4;
    let rounds: usize = 40;
    for round in 0..rounds {
        let decision_id = DecisionId::parse(format!("dec-race-complete-{round}"))?;
        let barrier = Arc::new(Barrier::new(worker_count));
        let acquired = Arc::new(AtomicUsize::new(0));
        let executed = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(worker_count);

        for idx in 0..worker_count {
            let claims = Arc::clone(&claims);
            let clock = Arc::clone(&clock);
            let barrier = Arc::clone(&barrier);
            let acquired = Arc::clone(&acquired);
            let executed = Arc::clone(&executed);
            let decision_id = decision_id.clone();
            handles.push(thread::spawn(move || -> Result<(), String> {
                let exec_id =
                    ExecutionId::parse(format!("worker-{idx}")).map_err(|e| e.to_string())?;
                barrier.wait();
                if let ClaimAcquisition::Acquired(lease) = claims
                    .try_acquire(&decision_id, ClaimNumber::first(), &exec_id, clock.as_ref())
                    .map_err(|e| e.to_string())?
                {
                    acquired.fetch_add(1, Ordering::SeqCst);
                    claims
                        .execute_guarded(&lease.token(), clock.as_ref(), |_| {
                            executed.fetch_add(1, Ordering::SeqCst);
                            Ok::<_, String>(())
                        })
                        .map_err(|e| e.to_string())?;
                    claims
                        .complete_lease(&lease.token(), None, clock.as_ref())
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }));
        }

        for handle in handles {
            handle
                .join()
                .map_err(|_| "worker thread panicked")?
                .map_err(|msg| format!("round {round} worker failed: {msg}"))?;
        }
        assert_eq!(acquired.load(Ordering::SeqCst), 1);
        assert_eq!(executed.load(Ordering::SeqCst), 1);
        assert!(claims.read_lease(&decision_id)?.is_none());
        assert!(store.read_handled_record(&decision_id)?.is_some());
    }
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

#[path = "claims/leases.rs"]
mod leases;

#[path = "claims/validation.rs"]
mod validation;
