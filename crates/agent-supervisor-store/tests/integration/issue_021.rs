use std::{
    env,
    error::Error,
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use agent_supervisor_domain::{
    CommitSha, NonEmptyText, PullRequestNumber, RepositoryId, Timestamp,
};
use agent_supervisor_store::claims::{
    ActionTrace, AuthorizedClaim, ClaimAcquisition, ClaimError, ClaimLease, ClaimNumber,
    ClaimStore, Clock, ExecutionId, GuardedActionError, ManualClock, ReconcileOutcome, TraceProbe,
    reconcile_decision,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunLock,
    RunLockAcquisition, RunMode, StateStore,
};

const ROOT_ENV: &str = "AGENT_SUPERVISOR_ISSUE_021_ROOT";
const ACTION_ENV: &str = "AGENT_SUPERVISOR_ISSUE_021_ACTION";
const DECISION: &str = "dec-crash-before-handled";
const START: &str = "2026-12-15T10:00:00Z";
const BEFORE_EXPIRY: &str = "2026-12-15T10:19:59.999999999Z";
const EXPIRY: &str = "2026-12-15T10:20:00Z";
const ACTION_PERSISTED: &str = "ISSUE_021_ACTION_PERSISTED";

static DIRECTORY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> io::Result<Self> {
        let sequence = DIRECTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-issue-021-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Routine(Child);

impl Drop for Routine {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct RecordedActions(PathBuf);

impl RecordedActions {
    fn new(root: &Path) -> Self {
        Self(root.join("external-actions.jsonl"))
    }

    fn perform(&self, authorized: &AuthorizedClaim, kind: &str) -> Result<(), Box<dyn Error>> {
        let trace = match kind {
            "workspace" => ActionTrace::detect_workspace(
                NonEmptyText::parse("workspace-relaunched")?,
                &authorized.workspace_marker(),
                authorized.lease().decision_id(),
            )
            .ok_or("workspace action did not carry its decision marker")?,
            "merge" => ActionTrace::MergedPullRequest {
                repository: RepositoryId::parse("example/project")?,
                pull_request: PullRequestNumber::new(21)?,
                head_sha: Some(CommitSha::parse(
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                )?),
                marker: Some(authorized.marker()),
            },
            _ => return Err("unknown fixture action".into()),
        };
        let mut file = OpenOptions::new().create(true).append(true).open(&self.0)?;
        serde_json::to_writer(&mut file, &trace)?;
        writeln!(file)?;
        file.sync_all()?;
        Ok(())
    }

    fn read(&self) -> Result<Vec<ActionTrace>, Box<dyn Error>> {
        match fs::read_to_string(&self.0) {
            Ok(contents) => contents
                .lines()
                .map(|line| serde_json::from_str(line).map_err(Into::into))
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }
}

impl TraceProbe for RecordedActions {
    fn find_traces(
        &self,
        decision: &DecisionRecord,
        _expired_lease: &ClaimLease,
    ) -> Result<Vec<ActionTrace>, ClaimError> {
        self.read().map_err(|error| ClaimError::TraceProbeFailed {
            decision_id: decision.id().clone(),
            detail: error.to_string(),
        })
    }
}

fn acquire_run_lock(store: &StateStore) -> Result<RunLock, Box<dyn Error>> {
    match store.try_acquire_run_lock()? {
        RunLockAcquisition::Acquired(lock) => Ok(lock),
        RunLockAcquisition::Busy => Err("run lock unexpectedly held".into()),
    }
}

fn prepare_decision(store: &StateStore) -> Result<(DecisionId, ManualClock), Box<dyn Error>> {
    let id = DecisionId::parse(DECISION)?;
    let clock = ManualClock::new(Timestamp::parse(START)?);
    let mut state = MachineState::empty(RunMode::Live, clock.now()?);
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("handle_pr")?,
        vec!["github:example/project#21:comment=IC_crash".parse()?],
        NonEmptyText::parse("Recover an interrupted bot action")?,
        clock.now()?,
    )?)?;
    state.mark_decision_sent(&id, clock.now()?)?;
    acquire_run_lock(store)?.save_state(&state)?;
    Ok((id, clock))
}

#[test]
fn routine_performs_action_then_waits_before_handled() -> Result<(), Box<dyn Error>> {
    let Some(root) = env::var_os(ROOT_ENV) else {
        return Ok(());
    };
    let store = StateStore::new(PathBuf::from(root), RunMode::Live);
    let actions = RecordedActions::new(store.paths().root());
    let claims = ClaimStore::from_store(&store);
    let lease = claims
        .read_lease(&DecisionId::parse(DECISION)?)?
        .ok_or("child routine has no lease")?;
    let clock = ManualClock::new(Timestamp::parse(START)?);
    claims
        .execute_guarded(&lease.token(), &clock, |authorized| {
            actions.perform(authorized, &env::var(ACTION_ENV)?)
        })
        .map_err(|error| error.to_string())?;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{ACTION_PERSISTED}")?;
    stdout.flush()?;
    let mut resume = [0_u8];
    io::stdin().read_exact(&mut resume)?;
    claims.complete_lease(&lease.token(), None, &clock)?;
    Ok(())
}

fn kill_after_action(root: &Path, kind: &str) -> Result<(), Box<dyn Error>> {
    let mut routine = Routine(
        Command::new(env::current_exe()?)
            .args([
                "--exact",
                "issue_021::routine_performs_action_then_waits_before_handled",
                "--nocapture",
            ])
            .env(ROOT_ENV, root)
            .env(ACTION_ENV, kind)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?,
    );
    let stdout = routine.0.stdout.take().ok_or("missing child stdout")?;
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                Ok(line) if line.contains(ACTION_PERSISTED) => {
                    let _ = sender.send(Ok(()));
                    return;
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = sender.send(Err(error));
                    return;
                }
            }
        }
    });
    receiver.recv_timeout(Duration::from_secs(10))??;
    assert!(routine.0.try_wait()?.is_none());
    routine.0.kill()?;
    assert!(!routine.0.wait()?.success());
    reader.join().map_err(|_| "child output reader failed")?;
    Ok(())
}

fn assert_crash_recovery(kind: &str, sync_claim: bool) -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new()?;
    let store = StateStore::new(&directory.0, RunMode::Live);
    let (id, clock) = prepare_decision(&store)?;
    let claims = ClaimStore::from_store(&store);
    let mut state = store.load_state()?.ok_or("missing initial state")?;
    let ClaimAcquisition::Acquired(lease) = claims.try_acquire_for_decision(
        state.active_decision(&id).ok_or("missing sent decision")?,
        &ExecutionId::parse("routine-killed-after-action")?,
        &clock,
    )?
    else {
        return Err("initial routine did not acquire its lease".into());
    };
    if sync_claim {
        state.mark_decision_claimed(&id, lease.claim_number().as_non_zero(), clock.now()?)?;
        acquire_run_lock(&store)?.save_state(&state)?;
    }
    kill_after_action(&directory.0, kind)?;
    assert!(store.read_handled_record(&id)?.is_none());
    assert_eq!(claims.read_lease(&id)?, Some(lease.clone()));
    let actions = RecordedActions::new(&directory.0);
    let original_actions = actions.read()?;
    assert_eq!(original_actions.len(), 1);
    assert_eq!(
        original_actions.first().and_then(ActionTrace::marker),
        Some(&lease.marker())
    );

    let restarted = StateStore::new(&directory.0, RunMode::Live);
    let lock = acquire_run_lock(&restarted)?;
    let mut recovered = restarted.load_state()?.ok_or("missing state after crash")?;
    assert_eq!(
        recovered.active_decision(&id).map(DecisionRecord::status),
        Some(if sync_claim {
            DecisionStatus::Claimed
        } else {
            DecisionStatus::Sent
        })
    );
    if sync_claim {
        clock.set(Timestamp::parse(BEFORE_EXPIRY)?)?;
        let before = reconcile_decision(&lock, &mut recovered, &id, &clock, &actions)?;
        assert!(matches!(before, ReconcileOutcome::ActiveLease { .. }));
        assert!(!before.allows_dispatch());
        assert!(restarted.read_handled_record(&id)?.is_none());
    }

    clock.set(Timestamp::parse(EXPIRY)?)?;
    let outcome = reconcile_decision(&lock, &mut recovered, &id, &clock, &actions)?;
    assert!(!outcome.allows_dispatch());
    let ReconcileOutcome::RecoveredHandledFromTraces {
        expired_lease,
        traces,
        record,
    } = outcome
    else {
        return Err(format!("expected recovery from persisted action, got {outcome:?}").into());
    };
    assert_eq!(expired_lease, lease);
    assert_eq!(traces, original_actions);
    assert_eq!(
        record.claim_number(),
        Some(lease.claim_number().as_non_zero())
    );
    assert_eq!(record.handled_at(), &Timestamp::parse(EXPIRY)?);
    assert_eq!(restarted.read_handled_record(&id)?, Some(record.clone()));
    assert!(recovered.active_decision(&id).is_none());
    assert_eq!(
        recovered
            .historical_decision(&id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert!(claims.read_lease(&id)?.is_none());
    assert_eq!(restarted.load_state()?, Some(recovered));
    lock.release()?;

    let lock = acquire_run_lock(&restarted)?;
    let mut recovered = restarted.load_state()?.ok_or("missing handled state")?;
    assert_eq!(
        reconcile_decision(&lock, &mut recovered, &id, &clock, &actions)?,
        ReconcileOutcome::AlreadyTerminal {
            status: DecisionStatus::Handled
        }
    );
    assert_eq!(
        claims.try_acquire(
            &id,
            ClaimNumber::new(2)?,
            &ExecutionId::parse("retry")?,
            &clock
        )?,
        ClaimAcquisition::AlreadyHandled(record)
    );
    let late = claims.execute_guarded(&lease.token(), &clock, |authorized| {
        actions.perform(authorized, kind)
    });
    assert!(matches!(
        late,
        Err(GuardedActionError::Claim(ClaimError::AlreadyHandled { .. }))
    ));
    assert_eq!(actions.read()?, original_actions);
    Ok(())
}

#[test]
fn killed_routine_after_workspace_launch_is_recovered_without_duplicate_action()
-> Result<(), Box<dyn Error>> {
    assert_crash_recovery("workspace", true)
}

#[test]
fn killed_routine_after_pr_merge_is_recovered_without_duplicate_action()
-> Result<(), Box<dyn Error>> {
    assert_crash_recovery("merge", false)
}

#[test]
fn late_execution_with_stale_claim_cannot_duplicate_successor_action() -> Result<(), Box<dyn Error>>
{
    let directory = TestDirectory::new()?;
    let store = StateStore::new(&directory.0, RunMode::Live);
    let (id, clock) = prepare_decision(&store)?;
    let claims = ClaimStore::from_store(&store);
    let actions = RecordedActions::new(&directory.0);
    let lock = acquire_run_lock(&store)?;
    let mut state = store.load_state()?.ok_or("missing sent state")?;
    let decision = state.active_decision(&id).ok_or("missing sent decision")?;
    let ClaimAcquisition::Acquired(first) = claims.try_acquire_for_decision(
        decision,
        &ExecutionId::parse("slow-execution")?,
        &clock,
    )?
    else {
        return Err("missing first claim".into());
    };
    clock.set(Timestamp::parse(EXPIRY)?)?;
    assert_eq!(
        reconcile_decision(&lock, &mut state, &id, &clock, &actions)?,
        ReconcileOutcome::RequeuedPending {
            expired_lease: first.clone(),
            next_claim_number: ClaimNumber::new(2)?
        }
    );
    state.mark_decision_sent(&id, clock.now()?)?;
    lock.save_state(&state)?;
    let decision = state
        .active_decision(&id)
        .ok_or("missing resent decision")?;
    let ClaimAcquisition::Acquired(second) = claims.try_acquire_for_decision(
        decision,
        &ExecutionId::parse("fresh-execution")?,
        &clock,
    )?
    else {
        return Err("missing successor claim".into());
    };
    assert_eq!(second.claim_number(), ClaimNumber::new(2)?);
    claims
        .execute_guarded(&second.token(), &clock, |authorized| {
            actions.perform(authorized, "workspace")
        })
        .map_err(|error| error.to_string())?;
    let original_actions = actions.read()?;
    assert_eq!(original_actions.len(), 1);
    assert_eq!(
        original_actions.first().and_then(ActionTrace::marker),
        Some(&second.marker())
    );
    let late = claims.execute_guarded(&first.token(), &clock, |authorized| {
        actions.perform(authorized, "workspace")
    });
    assert_eq!(actions.read()?, original_actions);
    assert!(
        matches!(late, Err(GuardedActionError::Claim(ClaimError::StaleClaimNumber { active, presented, .. })) if active == ClaimNumber::new(2)? && presented == ClaimNumber::first())
    );
    assert_eq!(claims.read_lease(&id)?, Some(second.clone()));
    assert!(store.read_handled_record(&id)?.is_none());
    claims.complete_lease(&second.token(), None, &clock)?;
    assert!(matches!(
        reconcile_decision(&lock, &mut state, &id, &clock, &actions)?,
        ReconcileOutcome::CompletedFromHandledRecord { .. }
    ));
    assert_eq!(actions.read()?, original_actions);
    Ok(())
}
