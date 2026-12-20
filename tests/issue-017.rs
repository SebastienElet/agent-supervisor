#[path = "support/planning.rs"]
#[expect(
    dead_code,
    reason = "integration suites use different scheduling entry points"
)]
mod scheduling;
use scheduling::run_pass;

use std::{
    collections::BTreeSet,
    env,
    error::Error,
    fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use agent_supervisor::{
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
    run::{
        AdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError, RunReport, RunStatus,
        WakeupBatch, WakeupDispatcher, WakeupOutcome,
    },
    state::{
        ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, Comment, CommitSha,
        ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest, PullRequestInput,
        PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
    },
    store::{
        DecisionRecord, DecisionStatus, MachineState, RunLockAcquisition, RunMode, StateStore,
    },
};

const ROOT_ENV: &str = "AGENT_SUPERVISOR_ISSUE_017_ROOT";
const PHASE_ENV: &str = "AGENT_SUPERVISOR_ISSUE_017_PHASE";
const INITIAL_AT: &str = "2026-12-15T14:00:00Z";
const PENDING_AT: &str = "2026-12-15T14:01:00Z";
const INTERRUPTED_AT: &str = "2026-12-15T14:02:00Z";
const RESTART_AT: &str = "2026-12-15T14:04:00Z";
const BEFORE: &[&str] = &["IC_prior"];
const INTERRUPTED: &[&str] = &["IC_prior", "IC_new_1", "IC_new_2"];
const RESTARTED: &[&str] = &["IC_prior", "IC_new_1", "IC_new_2", "IC_downtime"];
const TIMEOUT: Duration = Duration::from_secs(10);

static DIR_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, Box<dyn Error>> {
        let sequence = DIR_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-issue-017-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Helper {
    child: Child,
    messages: Receiver<String>,
}

impl Helper {
    fn spawn(root: &Path, phase: &str) -> Result<Self, Box<dyn Error>> {
        let mut child = Command::new(env::current_exe()?)
            .args(["--ignored", "--exact", "restart_subprocess", "--nocapture"])
            .env(ROOT_ENV, root)
            .env(PHASE_ENV, phase)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("missing helper stdout")?;
        let (sender, messages) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(message) = line.strip_prefix("ISSUE_017:")
                    && sender.send(message.to_owned()).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self { child, messages })
    }

    fn message(&self) -> Result<String, Box<dyn Error>> {
        Ok(self.messages.recv_timeout(TIMEOUT)?)
    }

    fn report(&mut self) -> Result<RunReport, Box<dyn Error>> {
        let message = self.message()?;
        let report = serde_json::from_str(
            message
                .strip_prefix("REPORT:")
                .ok_or("missing run report")?,
        )?;
        assert!(self.wait()?.success());
        Ok(report)
    }

    fn wait(&mut self) -> Result<ExitStatus, Box<dyn Error>> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err("helper did not exit within timeout".into());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Fixtures(AdapterResult);

impl HerdrSource for Fixtures {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!("fixtures/herdr/snapshot_no_agents.json"))
    }
}

impl AdapterSource for Fixtures {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

impl CodexbarRunner for Fixtures {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("offline fixture".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("fixtures/codexbar/codex_usage_ok.json").to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("offline fixture".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("fixtures/codexbar/codex_guard_ok.json").to_owned(),
            stderr: String::new(),
        })
    }
}

fn snapshot(at: &str, comment_ids: &[&str]) -> Result<AdapterResult, Box<dyn Error>> {
    let timestamp = Timestamp::parse(at)?;
    let comments = comment_ids
        .iter()
        .map(|id| {
            Comment::new(
                ExternalId::parse(*id)?,
                ActorId::parse("reviewer")?,
                Timestamp::parse(PENDING_AT)?,
                Timestamp::parse(PENDING_AT)?,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let pull_request = PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/service")?,
        number: PullRequestNumber::new(17)?,
        title: NonEmptyText::parse("Restart fixture")?,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse("a".repeat(40))?,
        author: ActorId::parse("author")?,
        updated_at: timestamp.clone(),
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        comments,
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: timestamp,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            1,
            Some(4999),
            Some(5000),
            None,
        )?,
        pull_requests: vec![pull_request],
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?)
}

fn pass(
    store: &StateStore,
    at: &str,
    comments: &[&str],
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, Box<dyn Error>> {
    let fixtures = Fixtures(snapshot(at, comments)?);
    Ok(run_pass(
        store,
        Timestamp::parse(at)?,
        &fixtures,
        &fixtures,
        &fixtures,
        dispatcher,
    )?)
}

fn emit(message: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "ISSUE_017:{message}")?;
    stdout.flush()
}

fn pause() -> io::Result<()> {
    emit("READY")?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Err(io::Error::other("helper must be killed at the rendezvous"))
}

struct DisconnectedDispatch;
impl WakeupDispatcher for DisconnectedDispatch {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        Err(RunError::WakeupDispatch {
            message: "connection lost".to_owned(),
        })
    }
}

struct PausedDispatch;

impl WakeupDispatcher for PausedDispatch {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        pause().map_err(|error| RunError::WakeupDispatch {
            message: error.to_string(),
        })?;
        Ok(WakeupOutcome::Skipped)
    }
}

#[test]
#[ignore = "subprocess entry point invoked with an isolated state root"]
fn restart_subprocess() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env::var_os(ROOT_ENV).ok_or("missing helper root")?);
    let store = StateStore::new(&root, RunMode::Live);
    match env::var(PHASE_ENV)?.as_str() {
        "staged" | "truncated" => {
            let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
                return Err("helper could not acquire run lock".into());
            };
            let candidate: MachineState =
                serde_json::from_slice(&fs::read(root.join("candidate.json"))?)?;
            let staged = lock.stage_state(&candidate)?;
            if env::var(PHASE_ENV)? == "truncated" {
                fs::OpenOptions::new()
                    .write(true)
                    .open(staged.temp_path())?
                    .set_len(31)?;
            }
            emit(&format!("TEMP:{}", staged.temp_path().display()))?;
            pause()?;
            staged.commit()?;
        }
        "committed" => {
            pass(&store, INTERRUPTED_AT, INTERRUPTED, &PausedDispatch)?;
        }
        "restart" => {
            let report = pass(&store, RESTART_AT, RESTARTED, &DisabledWakeupDispatcher)?;
            emit(&format!("REPORT:{}", serde_json::to_string(&report)?))?;
        }
        phase => return Err(format!("unknown helper phase: {phase}").into()),
    }
    Ok(())
}

fn expected_events(ids: &[&str]) -> BTreeSet<String> {
    ids.iter()
        .map(|id| format!("github:acme/service#17:comment={id}"))
        .collect()
}

fn assert_replayed_events(
    store: &StateStore,
    initial: &MachineState,
    report: &RunReport,
    new_ids: &[&str],
) -> Result<MachineState, Box<dyn Error>> {
    assert_eq!(report.status, RunStatus::Evaluated);
    assert_eq!(
        report
            .new_events
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>(),
        expected_events(new_ids)
    );
    assert_eq!(report.counters.events_detected, new_ids.len());
    assert_eq!(report.counters.decisions_created, new_ids.len());
    assert_eq!(report.pending_decisions.len(), RESTARTED.len());
    let recovered = store.load_state()?.ok_or("missing recovered state")?;
    assert_eq!(
        recovered.adapter(AdapterId::Github),
        Some(&snapshot(RESTART_AT, RESTARTED)?)
    );
    assert_eq!(recovered.decisions().len(), RESTARTED.len());
    assert!(recovered.history().is_empty());
    assert!(
        recovered
            .decisions()
            .iter()
            .all(|decision| decision.status() == DecisionStatus::Pending)
    );
    assert_eq!(
        recovered
            .decisions()
            .iter()
            .flat_map(DecisionRecord::event_ids)
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>(),
        expected_events(RESTARTED)
    );
    for prior in initial.decisions() {
        assert_eq!(recovered.active_decision(prior.id()), Some(prior));
    }
    Ok(recovered)
}

fn assert_recovery(phase: &str) -> Result<(), Box<dyn Error>> {
    let temp = TempDir::new()?;
    let store = StateStore::new(temp.0.join("interrupted"), RunMode::Live);
    let reference = StateStore::new(temp.0.join("reference"), RunMode::Live);
    for target in [&store, &reference] {
        let baseline = pass(target, INITIAL_AT, &[], &DisabledWakeupDispatcher)?;
        assert_eq!(baseline.status, RunStatus::BaselineInitialized);
        let prior = pass(target, PENDING_AT, BEFORE, &DisabledWakeupDispatcher)?;
        assert_eq!(prior.counters.decisions_created, 1);
    }
    let initial_bytes = fs::read(store.paths().state_file())?;
    let initial = store.load_state()?.ok_or("missing initial state")?;
    let candidate_report = pass(
        &reference,
        INTERRUPTED_AT,
        INTERRUPTED,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(candidate_report.counters.events_detected, 2);
    assert_eq!(candidate_report.counters.decisions_created, 2);
    reserve_committed_reference(phase, &reference)?;
    let candidate_bytes = fs::read(reference.paths().state_file())?;
    fs::write(
        store.paths().root().join("candidate.json"),
        &candidate_bytes,
    )?;

    let mut interrupted = Helper::spawn(store.paths().root(), phase)?;
    let staged_path = if phase == "committed" {
        None
    } else {
        let message = interrupted.message()?;
        let path = PathBuf::from(
            message
                .strip_prefix("TEMP:")
                .ok_or("missing temporary path")?,
        );
        assert_eq!(path.parent(), Some(store.paths().state_dir()));
        let staged = serde_json::from_slice::<MachineState>(&fs::read(&path)?);
        if phase == "truncated" {
            assert!(staged.is_err());
        } else {
            assert_eq!(
                staged?,
                reference.load_state()?.ok_or("missing candidate state")?
            );
        }
        Some(path)
    };
    assert_eq!(interrupted.message()?, "READY");
    assert!(matches!(
        store.try_acquire_run_lock()?,
        RunLockAcquisition::Busy
    ));
    let lock_metadata = fs::read(store.paths().lock_file())?;
    assert_eq!(
        String::from_utf8(lock_metadata.clone())?,
        format!("pid={}\n", interrupted.child.id())
    );
    let expected_bytes = if phase == "committed" {
        &candidate_bytes
    } else {
        &initial_bytes
    };
    assert_eq!(&fs::read(store.paths().state_file())?, expected_bytes);
    interrupted.child.kill()?;
    assert!(!interrupted.wait()?.success());
    assert_eq!(&fs::read(store.paths().state_file())?, expected_bytes);
    assert_eq!(fs::read(store.paths().lock_file())?, lock_metadata);
    if let Some(path) = &staged_path {
        assert!(path.exists());
    }

    let mut restarted = Helper::spawn(store.paths().root(), "restart")?;
    let report = restarted.report()?;
    let new_ids: &[&str] = if phase == "committed" {
        &["IC_downtime"]
    } else {
        &["IC_new_1", "IC_new_2", "IC_downtime"]
    };
    let recovered = assert_replayed_events(&store, &initial, &report, new_ids)?;
    if let Some(path) = staged_path {
        assert!(!path.exists());
    }
    assert_eq!(
        fs::read_to_string(store.paths().lock_file())?,
        format!("pid={}\n", restarted.child.id())
    );

    let mut repeated = Helper::spawn(store.paths().root(), "restart")?;
    let replay = repeated.report()?;
    assert_eq!(replay.status, RunStatus::Evaluated);
    assert_eq!(replay.counters.events_detected, 0);
    assert_eq!(replay.counters.decisions_created, 0);
    assert_eq!(replay.pending_decisions, report.pending_decisions);
    assert_eq!(store.load_state()?, Some(recovered));
    Ok(())
}

#[test]
fn killed_staged_write_preserves_previous_state_and_replays_all_events()
-> Result<(), Box<dyn Error>> {
    assert_recovery("staged")
}

#[test]
fn killed_partial_write_is_discarded_without_losing_events() -> Result<(), Box<dyn Error>> {
    assert_recovery("truncated")
}

#[test]
fn killed_run_after_commit_keeps_pending_decisions_without_duplicates() -> Result<(), Box<dyn Error>>
{
    assert_recovery("committed")
}

fn reserve_committed_reference(phase: &str, reference: &StateStore) -> Result<(), Box<dyn Error>> {
    if phase == "committed" {
        assert!(
            pass(
                reference,
                INTERRUPTED_AT,
                INTERRUPTED,
                &DisconnectedDispatch
            )
            .is_err()
        );
        assert_eq!(
            reference
                .load_state()?
                .ok_or("state")?
                .planning()
                .reservations
                .len(),
            1
        );
    }
    Ok(())
}
