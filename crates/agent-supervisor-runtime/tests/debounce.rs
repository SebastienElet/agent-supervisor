#[path = "../../../tests/support/planning.rs"]
#[expect(
    dead_code,
    reason = "integration suites use different scheduling entry points"
)]
mod scheduling;
use scheduling::{run_pass, run_pass_with_policy};

use std::{
    collections::HashMap,
    env,
    error::Error,
    fs,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, Comment, CommitSha, ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest,
    PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_planning::wakeup::{
    UtcOffset, WakeupBlockReason, WakeupDeferral, WakeupGate, WakeupPolicy, WindowTimezone,
};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use agent_supervisor_runtime::run::{
    AdapterSource, DEFAULT_POLL_INTERVAL, HerdrSource, KIND_CI_FAILURE, KIND_CI_PASSED,
    KIND_DECLARED_BLOCKED, KIND_PR_COMMENT, RunError, RunReport, WakeupBatch, WakeupDispatcher,
    WakeupOutcome, evaluate_state_wakeup_gate, evaluate_wakeup_gate, extract_wakeup_timestamps,
    is_within_weekday_window,
};
use agent_supervisor_store::claims::{Clock, ManualClock};
use agent_supervisor_store::store::{
    DecisionId, DecisionStatus, HandledRecord, RunLockAcquisition, RunMode, StateStore,
};

const HERDR_EMPTY_FIXTURE: &str =
    include_str!("../../../tests/fixtures/herdr/snapshot_no_agents.json");
const CODEX_USAGE_OK: &str = include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json");
const CODEX_GUARD_OK: &str = include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json");

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-debounce-{prefix}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct StaticHerdr {
    snapshot: HerdrSnapshot,
}

impl StaticHerdr {
    fn ok() -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            snapshot: parse_snapshot_str(HERDR_EMPTY_FIXTURE)?,
        })
    }
}

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }
}

struct StubCodexbar {
    usage: HashMap<Provider, Result<CommandOutput, RunnerError>>,
    guard: HashMap<(Provider, GuardWindow), Result<CommandOutput, RunnerError>>,
}

impl StubCodexbar {
    fn codex_eligible() -> Self {
        let mut usage = HashMap::new();
        usage.insert(
            Provider::Codex,
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: CODEX_USAGE_OK.to_owned(),
                stderr: String::new(),
            }),
        );
        let mut guard = HashMap::new();
        guard.insert(
            (Provider::Codex, GuardWindow::Weekly),
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: CODEX_GUARD_OK.to_owned(),
                stderr: String::new(),
            }),
        );
        Self { usage, guard }
    }

    fn all_unavailable() -> Self {
        Self {
            usage: HashMap::new(),
            guard: HashMap::new(),
        }
    }
}

impl CodexbarRunner for StubCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        self.usage
            .get(&provider)
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        self.guard
            .get(&(provider, window))
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }
}

struct StubAdapter {
    result: AdapterResult,
}

impl StubAdapter {
    const fn ok(result: AdapterResult) -> Self {
        Self { result }
    }
}

impl AdapterSource for StubAdapter {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.result.clone())
    }
}

struct RecordingDispatcher {
    outcome: Result<WakeupOutcome, String>,
    batches: Mutex<Vec<WakeupBatch>>,
}

impl RecordingDispatcher {
    const fn accepting() -> Self {
        Self {
            outcome: Ok(WakeupOutcome::Sent),
            batches: Mutex::new(Vec::new()),
        }
    }

    const fn skipping() -> Self {
        Self {
            outcome: Ok(WakeupOutcome::Skipped),
            batches: Mutex::new(Vec::new()),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            outcome: Err(message.to_owned()),
            batches: Mutex::new(Vec::new()),
        }
    }

    fn batches(&self) -> Vec<WakeupBatch> {
        self.batches
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl WakeupDispatcher for RecordingDispatcher {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        if let Ok(mut guard) = self.batches.lock() {
            guard.push(batch.clone());
        }
        self.outcome
            .as_ref()
            .map(|outcome| *outcome)
            .map_err(|_| RunError::WebhookRejected { status_code: 503 })
    }
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn ci_run(
    id: &str,
    name: &str,
    attempt: u32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    at: &Timestamp,
) -> Result<CiRun, Box<dyn Error>> {
    Ok(CiRun::new(
        ExternalId::parse(id)?,
        NonEmptyText::parse(name)?,
        attempt,
        status,
        conclusion,
        Some(at.clone()),
    )?)
}

fn ci_done(
    id: &str,
    attempt: u32,
    conclusion: CiConclusion,
    at: &Timestamp,
) -> Result<CiRun, Box<dyn Error>> {
    ci_run(id, "ci", attempt, CiStatus::Completed, Some(conclusion), at)
}

fn comment(id: &str, author: &str, at: &Timestamp) -> Result<Comment, Box<dyn Error>> {
    Ok(Comment::new(
        ExternalId::parse(id)?,
        ActorId::parse(author)?,
        at.clone(),
        at.clone(),
    )?)
}

fn pr_snapshot(
    at: &Timestamp,
    ci_runs: Vec<CiRun>,
    comments: Vec<Comment>,
) -> Result<AdapterResult, Box<dyn Error>> {
    let pr = PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/service")?,
        number: PullRequestNumber::new(42)?,
        title: NonEmptyText::parse("PR #42")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse(std::iter::repeat_n('a', 40).collect::<String>())?,
        author: ActorId::parse("seb")?,
        updated_at: at.clone(),
        ci_runs,
        reviews: Vec::new(),
        requested_reviewers: None,
        review_viewer: None,
        comments,
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            25,
            Some(4800),
            Some(5000),
            Some(ts("2026-12-31T23:59:59Z")?),
        )?,
        pull_requests: vec![pr],
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?)
}

struct RunHarness {
    _tmp: TempDir,
    store: StateStore,
    herdr: StaticHerdr,
    codexbar: StubCodexbar,
    dispatcher: RecordingDispatcher,
    clock: ManualClock,
}

impl RunHarness {
    fn new(label: &str, start_at: &str) -> Result<Self, Box<dyn Error>> {
        Self::with_mode(label, start_at, RunMode::Live)
    }

    fn with_mode(label: &str, start_at: &str, mode: RunMode) -> Result<Self, Box<dyn Error>> {
        let tmp = TempDir::new(label)?;
        let store = StateStore::new(tmp.path(), mode);
        Ok(Self {
            _tmp: tmp,
            store,
            herdr: StaticHerdr::ok()?,
            codexbar: StubCodexbar::codex_eligible(),
            dispatcher: RecordingDispatcher::accepting(),
            clock: ManualClock::new(ts(start_at)?),
        })
    }

    fn poll_pr(
        &self,
        ci_runs: Vec<CiRun>,
        comments: Vec<Comment>,
    ) -> Result<RunReport, Box<dyn Error>> {
        let now = self.clock.now()?;
        let snap = pr_snapshot(&now, ci_runs, comments)?;
        Ok(run_pass(
            &self.store,
            now,
            &self.herdr,
            &StubAdapter::ok(snap),
            &self.codexbar,
            &self.dispatcher,
        )?)
    }

    fn poll_custom(
        &self,
        ci_runs: Vec<CiRun>,
        comments: Vec<Comment>,
        codexbar: &dyn CodexbarRunner,
        dispatcher: &dyn WakeupDispatcher,
        policy: &WakeupPolicy,
    ) -> Result<RunReport, RunError> {
        let Ok(now) = self.clock.now() else {
            return Err(RunError::InvalidConfig {
                reason: "manual clock failed",
            });
        };
        let Ok(snap) = pr_snapshot(&now, ci_runs, comments) else {
            return Err(RunError::InvalidConfig {
                reason: "failed to construct snapshot",
            });
        };
        run_pass_with_policy(
            &self.store,
            now,
            &self.herdr,
            &StubAdapter::ok(snap),
            codexbar,
            dispatcher,
            policy,
        )
    }

    fn record_handled(&self, ids: &[DecisionId], at: &Timestamp) -> Result<(), Box<dyn Error>> {
        let RunLockAcquisition::Acquired(lock) = self.store.try_acquire_run_lock()? else {
            return Err("expected run lock to record handled decision".into());
        };
        for id in ids {
            lock.write_handled_record(&HandledRecord::new(id.clone(), at.clone(), None, None))?;
        }
        lock.release()?;
        Ok(())
    }
}

fn assert_deferral_unlocks_at_next_allowed(
    now: &str,
    history: &[Timestamp],
    policy: &WakeupPolicy,
    expected_reason: WakeupBlockReason,
    expected_next: &str,
) -> Result<(), Box<dyn Error>> {
    let gate = evaluate_wakeup_gate(&ts(now)?, history, policy)?;
    let WakeupGate::Defer(deferral) = gate else {
        return Err(format!("expected Defer at {now}, got {gate:?}").into());
    };
    assert_eq!(deferral.reason, expected_reason);
    assert_eq!(deferral.next_allowed_at, ts(expected_next)?);

    let at_next = evaluate_wakeup_gate(&deferral.next_allowed_at, history, policy)?;
    assert!(
        matches!(at_next, WakeupGate::Allow { .. }),
        "expected Allow at next_allowed_at={}, got {at_next:?}",
        deferral.next_allowed_at
    );
    Ok(())
}

#[path = "debounce/dispatch.rs"]
mod dispatch;

#[path = "debounce/windows.rs"]
mod windows;
