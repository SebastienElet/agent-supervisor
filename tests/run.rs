#[path = "support/planning.rs"]
#[expect(
    dead_code,
    reason = "integration suites use different scheduling entry points"
)]
mod scheduling;
use scheduling::run_pass;
use std::{
    collections::HashMap,
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use agent_supervisor::{
    digest::{
        DigestConfig, DigestError, GRAPHQL_PARTIAL_CODE, GithubRepo, GraphqlRequest,
        GraphqlTransport, RawGraphqlResponse,
    },
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{Agent, CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
    run::{
        AdapterSource, DisabledWakeupDispatcher, GithubAdapterSource, HerdrSource, KIND_CI_FAILURE,
        KIND_CI_PASSED, KIND_PR_APPROVED, KIND_PR_COMMENT, KIND_PR_TASK,
        KIND_REVIEW_CHANGES_REQUESTED, KIND_TICKET_UPDATE, RunError, RunReport, RunStatus,
        WakeupBatch, WakeupDispatcher, WakeupOutcome,
    },
    state::{
        ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
        CiStatus, Comment, CommentThread, CommitSha, ConsumptionUnit, ErrorCode, ExternalId, Forge,
        NonEmptyText, PartialError, PartialErrorScope, PullRequest, PullRequestInput,
        PullRequestNumber, PullRequestState, PullRequestTask, RepositoryId, Review, ReviewDecision,
        SCHEMA_VERSION, TaskState, ThreadStatus, Ticket, TicketInput, TicketKey, TicketState,
        Timestamp, Tracker,
    },
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, RunLockAcquisition, RunMode,
        StateStore,
    },
};

#[test]
fn legacy_handled_records_preserve_status_and_pass_observations() -> Result<(), Box<dyn Error>> {
    use agent_supervisor::store::MachineState;
    use serde_json::{Value, json};

    for (name, record, handled, acknowledged) in [
        ("extra", json!({"decision_id":"legacy", "handled_at":"2026-12-15T14:00:00Z", "outcome":"done", "reason":"complete", "action":"review", "note":"done", "pr":42}).to_string(), true, true),
        ("missing-time", json!({"decision_id":"legacy", "outcome":"done"}).to_string(), true, false),
        ("invalid-time", json!({"decision_id":"legacy", "handled_at":"invalid"}).to_string(), true, false),
        ("invalid-json", "{".to_owned(), true, false),
        ("wrong-id", json!({"decision_id":"other", "handled_at":"2026-12-15T14:00:00Z"}).to_string(), false, false),
    ] {
        let tmp = TempDir::new(name)?;
        let store = StateStore::new(tmp.path(), RunMode::Live);
        store.ensure_layout()?;
        let now = ts("2026-12-15T14:00:00Z")?;
        let id = DecisionId::parse("legacy")?;
        let mut state = MachineState::empty(RunMode::Live, now.clone());
        state.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(), DecisionKind::parse("pr_comment")?,
            vec![serde_json::from_value(json!("github:acme-corp/service#42:comment=comment-1"))?],
            NonEmptyText::parse("Review comment")?, now.clone(),
        )?)?;
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else { return Err("test lock busy".into()) };
        lock.save_state(&state)?;
        lock.release()?;
        fs::write(store.paths().handled_path(&id), &record)?;
        let before = fs::read(store.paths().state_file())?;
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["status", "--json", "--at", "2026-12-15T14:01:00Z", "--state-dir"])
            .arg(tmp.path()).env_clear().output()?;
        assert!(output.status.success(), "{name}: {}", String::from_utf8_lossy(&output.stderr));
        let status: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(status.pointer("/counters/decisions/handled"), Some(&json!(u8::from(handled))), "{name}");
        let log = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["top", "--snapshot", "--view", "log", "--at", "2026-12-15T14:01:00Z", "--state-dir"])
            .arg(tmp.path()).env_clear().output()?;
        assert!(log.status.success(), "{name}: {}", String::from_utf8_lossy(&log.stderr));
        assert_eq!(String::from_utf8(log.stdout)?.contains("acknowledged legacy"), acknowledged, "{name}");
        agent_supervisor::control::set_paused(store.paths(), true)?;
        for minute in [1, 2] {
            let report = run_pass(
                &store, ts(&format!("2026-12-15T14:0{minute}:00Z"))?,
                &StaticHerdr::failing("must not collect"),
                &StubAdapter::failing(AdapterId::Github, "must not collect"),
                &StubCodexbar::all_unavailable(),
                &RecordingDispatcher::failing("must not dispatch"),
            )?;
            assert_eq!(report.status, RunStatus::Paused);
            let observations: Value = serde_json::from_slice(&fs::read(tmp.path().join("observations.json"))?)?;
            let passes = observations.get("passes").and_then(Value::as_array).ok_or("passes")?;
            assert_eq!(passes.len(), minute);
            assert_eq!(passes.last().and_then(|pass| pass.get("at")), Some(&json!(format!("2026-12-15T14:0{minute}:00Z"))));
        }
        assert_eq!(fs::read(store.paths().state_file())?, before);
        assert_eq!(fs::read_to_string(store.paths().handled_path(&id))?, record);
    }
    Ok(())
}

#[test]
fn observation_persistence_warning_includes_the_underlying_error() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("observation-warning")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    agent_supervisor::control::set_paused(store.paths(), true)?;
    fs::write(tmp.path().join("observations.json"), b"{")?;
    let config = tmp.path().join("sources.json");
    fs::write(&config, b"{}")?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--repo",
            "acme-corp/service",
            "--observation-only",
            "--json",
            "--config",
        ])
        .arg(&config)
        .arg("--state-dir")
        .arg(tmp.path())
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = serde_json::from_slice::<serde_json::Value>(b"{")
        .err()
        .ok_or("expected JSON error")?;
    assert!(String::from_utf8(output.stderr)?.contains(&format!(
        "run: could not persist inspection observations: {expected}"
    )));
    Ok(())
}

const HERDR_EMPTY_FIXTURE: &str = include_str!("fixtures/herdr/snapshot_no_agents.json");
const GITHUB_COMPLETE_FIXTURE: &str = include_str!("fixtures/github_graphql_complete.json");
const CODEX_USAGE_OK: &str = include_str!("fixtures/codexbar/codex_usage_ok.json");
const CODEX_GUARD_OK: &str = include_str!("fixtures/codexbar/codex_guard_ok.json");

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-run-{prefix}-{}-{seq}",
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
    snapshot: Result<HerdrSnapshot, String>,
}

impl StaticHerdr {
    fn ok() -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            snapshot: Ok(parse_snapshot_str(HERDR_EMPTY_FIXTURE)?),
        })
    }

    fn failing(message: &str) -> Self {
        Self {
            snapshot: Err(message.to_owned()),
        }
    }
}

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        match &self.snapshot {
            Ok(snapshot) => Ok(snapshot.clone()),
            Err(message) => Err(HerdrError::CommandFailed {
                status_code: Some(1),
                stderr: message.clone(),
            }),
        }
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
    adapter: AdapterId,
    result: Result<AdapterResult, String>,
}

impl StubAdapter {
    const fn ok(result: AdapterResult) -> Self {
        Self {
            adapter: result.adapter(),
            result: Ok(result),
        }
    }

    fn failing(adapter: AdapterId, message: &str) -> Self {
        Self {
            adapter,
            result: Err(message.to_owned()),
        }
    }
}

impl AdapterSource for StubAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.adapter
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        match &self.result {
            Ok(result) => Ok(result.clone()),
            Err(message) => Err(RunError::Digest(DigestError::CommandFailed {
                exit_code: Some(1),
                stderr: message.clone(),
            })),
        }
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
        match &self.outcome {
            Ok(outcome) => Ok(*outcome),
            Err(message) => Err(RunError::WakeupDispatch {
                message: message.clone(),
            }),
        }
    }
}

struct CountingTransport {
    calls: Arc<AtomicUsize>,
    body: String,
}

impl CountingTransport {
    const fn new(calls: Arc<AtomicUsize>, body: String) -> Self {
        Self { calls, body }
    }
}

impl GraphqlTransport for CountingTransport {
    fn execute(&self, _request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(RawGraphqlResponse {
            status_code: 200,
            body: self.body.clone(),
        })
    }
}

struct PrBuilder {
    number: u64,
    head: char,
    is_draft: bool,
    updated_at: String,
    ci_runs: Vec<CiRun>,
    reviews: Vec<Review>,
    comments: Vec<Comment>,
    threads: Vec<CommentThread>,
    tasks: Vec<PullRequestTask>,
}

impl PrBuilder {
    fn open(number: u64, head: char, updated_at: &str) -> Self {
        Self {
            number,
            head,
            is_draft: false,
            updated_at: updated_at.to_owned(),
            ci_runs: Vec::new(),
            reviews: Vec::new(),
            comments: Vec::new(),
            threads: Vec::new(),
            tasks: Vec::new(),
        }
    }

    const fn draft(mut self, is_draft: bool) -> Self {
        self.is_draft = is_draft;
        self
    }

    fn ci(mut self, run: CiRun) -> Self {
        self.ci_runs.push(run);
        self
    }

    fn review(mut self, review: Review) -> Self {
        self.reviews.push(review);
        self
    }

    fn comment(mut self, comment: Comment) -> Self {
        self.comments.push(comment);
        self
    }

    fn thread(mut self, thread: CommentThread) -> Self {
        self.threads.push(thread);
        self
    }

    fn task(mut self, task: PullRequestTask) -> Self {
        self.tasks.push(task);
        self
    }

    fn build(self) -> Result<PullRequest, Box<dyn Error>> {
        Ok(PullRequest::new(PullRequestInput {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(self.number)?,
            title: NonEmptyText::parse(format!("PR #{}", self.number))?,
            state: PullRequestState::Open,
            is_draft: self.is_draft,
            head_sha: CommitSha::parse(std::iter::repeat_n(self.head, 40).collect::<String>())?,
            author: ActorId::parse("seb")?,
            updated_at: ts(&self.updated_at)?,
            ci_runs: self.ci_runs,
            reviews: self.reviews,
            comments: self.comments,
            threads: self.threads,
            tasks: self.tasks,
        })?)
    }
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn consumption(remaining: u64, reset_at: &str) -> Result<ApiConsumption, Box<dyn Error>> {
    Ok(ApiConsumption::new(
        ConsumptionUnit::Points,
        25,
        Some(remaining),
        Some(5000),
        Some(ts(reset_at)?),
    )?)
}

fn adapter_result(
    collected_at: &str,
    pull_requests: Vec<PullRequest>,
    tickets: Vec<Ticket>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: ts(collected_at)?,
        api_consumption: consumption(4800, "2026-12-15T15:00:00Z")?,
        pull_requests,
        tickets,
        partial_errors,
    })?)
}

fn ci_run(
    id: &str,
    name: &str,
    attempt: u32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    updated_at: &str,
) -> Result<CiRun, Box<dyn Error>> {
    Ok(CiRun::new(
        ExternalId::parse(id)?,
        NonEmptyText::parse(name)?,
        attempt,
        status,
        conclusion,
        Some(ts(updated_at)?),
    )?)
}

fn comment(id: &str, author: &str, at: &str) -> Result<Comment, Box<dyn Error>> {
    let stamp = ts(at)?;
    Ok(Comment::new(
        ExternalId::parse(id)?,
        ActorId::parse(author)?,
        stamp.clone(),
        stamp,
    )?)
}

fn review(
    id: &str,
    author: &str,
    decision: ReviewDecision,
    at: &str,
) -> Result<Review, Box<dyn Error>> {
    Ok(Review::new(
        ExternalId::parse(id)?,
        ActorId::parse(author)?,
        decision,
        Some(ts(at)?),
    )?)
}

fn task(id: &str, state: TaskState, at: &str) -> Result<PullRequestTask, Box<dyn Error>> {
    Ok(PullRequestTask::new(
        ExternalId::parse(id)?,
        state,
        NonEmptyText::parse(format!("Task {id}"))?,
        Some(ts(at)?),
    ))
}

fn ticket(id: &str, state: &str, at: &str) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        scheduling: agent_supervisor::plan::SchedulingMetadata {
            author: Some("acme-user".into()),
            structured: true,
            complete: true,
            ..Default::default()
        },
        has_open_pull_request: false,
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(id)?,
        key: TicketKey::parse(format!("acme/service#{id}"))?,
        title: NonEmptyText::parse(format!("Issue {id}"))?,
        state: TicketState::parse(state)?,
        updated_at: ts(at)?,
        coordinator: None,
        comments: Vec::new(),
    })?)
}

fn ci_running(id: &str, name: &str, attempt: u32, at: &str) -> Result<CiRun, Box<dyn Error>> {
    ci_run(id, name, attempt, CiStatus::InProgress, None, at)
}

fn ci_done(
    id: &str,
    name: &str,
    attempt: u32,
    conclusion: CiConclusion,
    at: &str,
) -> Result<CiRun, Box<dyn Error>> {
    ci_run(id, name, attempt, CiStatus::Completed, Some(conclusion), at)
}

fn run_with_result(
    store: &StateStore,
    at: &str,
    result: AdapterResult,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, Box<dyn Error>> {
    let herdr = StaticHerdr::ok()?;
    Ok(run_pass(
        store,
        ts(at)?,
        &herdr,
        &StubAdapter::ok(result),
        codexbar,
        dispatcher,
    )?)
}

mod support;

use support::write_executable;

fn setup_fake_cli_env(root: &Path) -> Result<(PathBuf, PathBuf, PathBuf, String), Box<dyn Error>> {
    let bin_dir = root.join("bin");
    let state_root = root.join("state");
    fs::create_dir_all(&bin_dir)?;

    let herdr_log = root.join("herdr.log");
    let gh_fixture_file = root.join("gh_body.json");
    let codex_usage_file = root.join("codex_usage.json");
    let codex_guard_file = root.join("codex_guard.json");
    let herdr_fixture_file = root.join("herdr_snapshot.json");

    fs::write(&herdr_fixture_file, HERDR_EMPTY_FIXTURE)?;
    fs::write(&gh_fixture_file, GITHUB_COMPLETE_FIXTURE)?;
    fs::write(&codex_usage_file, CODEX_USAGE_OK)?;
    fs::write(&codex_guard_file, CODEX_GUARD_OK)?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncat '{}'\n",
            herdr_log.display(),
            herdr_fixture_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\ncat > /dev/null\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\n",
            gh_fixture_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("codexbar"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ]; then\n  cat '{}'\n  exit 0\nfi\nif [ \"$1\" = \"guard\" ]; then\n  cat '{}'\n  exit 0\nfi\nexit 1\n",
            codex_usage_file.display(),
            codex_guard_file.display()
        ),
    )?;

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        env::var("PATH").unwrap_or_default()
    );
    Ok((state_root, herdr_log, gh_fixture_file, path_env))
}

#[test]
fn dry_run_distinguishes_events_decisions_and_wakeups_and_writes_only_dry_run_state()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dry-run-isolation")?;
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();

    let pr_t0 = PrBuilder::open(42, 'a', "2026-12-15T14:00:00Z")
        .ci(ci_running("ci-main", "ci", 1, "2026-12-15T14:00:00Z")?)
        .build()?;
    let pass1 = run_with_result(
        &dry_store,
        "2026-12-15T14:00:00Z",
        adapter_result("2026-12-15T14:00:00Z", vec![pr_t0], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;

    assert_eq!(pass1.mode, RunMode::DryRun);
    assert_eq!(pass1.status, RunStatus::BaselineInitialized);
    assert_eq!(pass1.counters.events_detected, 0);
    assert_eq!(pass1.counters.decisions_needed, 0);
    assert_eq!(pass1.counters.wakeups, 0);
    assert!(dry_store.paths().state_file().exists());
    assert!(!live_store.paths().state_file().exists());

    let pr_t1 = PrBuilder::open(42, 'b', "2026-12-15T14:02:00Z")
        .ci(ci_done(
            "ci-main",
            "ci",
            1,
            CiConclusion::Failure,
            "2026-12-15T14:02:00Z",
        )?)
        .ci(ci_done(
            "ci-docs",
            "docs",
            1,
            CiConclusion::Skipped,
            "2026-12-15T14:02:00Z",
        )?)
        .thread(CommentThread::new(
            ExternalId::parse("thread-1")?,
            ThreadStatus::Unresolved,
            false,
            vec![
                comment("c-1", "alice", "2026-12-15T14:01:00Z")?,
                comment("c-2", "bob", "2026-12-15T14:01:30Z")?,
            ],
        )?)
        .build()?;

    let pass2 = run_with_result(
        &dry_store,
        "2026-12-15T14:02:00Z",
        adapter_result("2026-12-15T14:02:00Z", vec![pr_t1], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;

    assert_eq!(pass2.status, RunStatus::Evaluated);
    assert_eq!(pass2.counters.events_detected, 5);
    assert_eq!(pass2.counters.decisions_created, 2);
    assert_eq!(pass2.counters.decisions_needed, 2);
    assert_eq!(pass2.counters.wakeups, 1);
    assert_eq!(pass2.sent_decisions.len(), 2);
    assert!(pass2.pending_decisions.is_empty());
    assert!(dispatcher.batches().is_empty());
    assert!(!live_store.paths().state_file().exists());
    assert!(!live_store.paths().lock_file().exists());
    assert!(!live_store.paths().claims_dir().exists());
    assert!(!live_store.paths().handled_dir().exists());
    assert!(!dry_store.paths().claims_dir().exists());
    assert!(!dry_store.paths().handled_dir().exists());

    let persisted = dry_store.load_state()?.ok_or("expected dry-run state")?;
    let kinds: Vec<&str> = persisted
        .decisions()
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(persisted.mode(), RunMode::DryRun);
    assert_eq!(kinds.len(), 2);
    assert!(kinds.contains(&KIND_CI_FAILURE));
    assert!(kinds.contains(&KIND_PR_COMMENT));
    for decision in persisted.decisions() {
        assert!(pass2.sent_decisions.contains(decision.id()));
        assert_eq!(decision.status(), DecisionStatus::Sent);
        let transition = decision
            .transitions()
            .last()
            .ok_or("expected sent transition")?;
        assert_eq!(transition.to(), DecisionStatus::Sent);
        assert_eq!(transition.at(), &ts("2026-12-15T14:02:00Z")?);
    }
    Ok(())
}

#[test]
fn dry_run_leaves_existing_live_state_untouched() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dry-run-preserves-live")?;
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = DisabledWakeupDispatcher;

    let pr = PrBuilder::open(9, 'a', "2026-12-15T14:00:00Z").build()?;
    let snap = adapter_result("2026-12-15T14:00:00Z", vec![pr], Vec::new(), Vec::new())?;
    let _ = run_pass(
        &live_store,
        ts("2026-12-15T14:00:00Z")?,
        &herdr,
        &StubAdapter::ok(snap.clone()),
        &codexbar,
        &dispatcher,
    )?;
    let live_bytes_before = fs::read(live_store.paths().state_file())?;

    let _ = run_pass(
        &dry_store,
        ts("2026-12-15T14:01:00Z")?,
        &herdr,
        &StubAdapter::ok(snap),
        &codexbar,
        &dispatcher,
    )?;

    assert_eq!(
        fs::read(live_store.paths().state_file())?,
        live_bytes_before
    );
    assert!(dry_store.paths().state_file().exists());
    Ok(())
}

fn reevaluation_snapshots() -> Result<[AdapterResult; 3], Box<dyn Error>> {
    let s0 = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![
            PrBuilder::open(42, 'a', "2026-12-15T14:00:00Z")
                .ci(ci_running("ci-main", "ci", 1, "2026-12-15T14:00:00Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s1 = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            PrBuilder::open(42, 'a', "2026-12-15T14:02:00Z")
                .ci(ci_done(
                    "ci-main",
                    "ci",
                    1,
                    CiConclusion::Failure,
                    "2026-12-15T14:02:00Z",
                )?)
                .review(review(
                    "rev-1",
                    "alice",
                    ReviewDecision::ChangesRequested,
                    "2026-12-15T14:01:00Z",
                )?)
                .thread(CommentThread::new(
                    ExternalId::parse("thread-1")?,
                    ThreadStatus::Unresolved,
                    false,
                    vec![comment("c-1", "alice", "2026-12-15T14:01:10Z")?],
                )?)
                .task(task("task-1", TaskState::Open, "2026-12-15T14:01:20Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s2 = adapter_result(
        "2026-12-15T14:05:00Z",
        vec![
            PrBuilder::open(42, 'a', "2026-12-15T14:05:00Z")
                .ci(ci_done(
                    "ci-main",
                    "ci",
                    1,
                    CiConclusion::Failure,
                    "2026-12-15T14:02:00Z",
                )?)
                .ci(ci_done(
                    "ci-main",
                    "ci",
                    2,
                    CiConclusion::Success,
                    "2026-12-15T14:04:30Z",
                )?)
                .review(review(
                    "rev-1",
                    "alice",
                    ReviewDecision::ChangesRequested,
                    "2026-12-15T14:01:00Z",
                )?)
                .review(review(
                    "rev-2",
                    "alice",
                    ReviewDecision::Approved,
                    "2026-12-15T14:04:40Z",
                )?)
                .comment(comment("c-top", "bob", "2026-12-15T14:04:50Z")?)
                .thread(CommentThread::new(
                    ExternalId::parse("thread-1")?,
                    ThreadStatus::Resolved,
                    false,
                    vec![comment("c-1", "alice", "2026-12-15T14:01:10Z")?],
                )?)
                .task(task("task-1", TaskState::Resolved, "2026-12-15T14:04:00Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    Ok([s0, s1, s2])
}

#[test]
fn dry_run_sent_decisions_are_not_replayed_and_are_obsoleted_when_unjustified()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dry-run-no-replay")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let [baseline, justified, resolved] = reevaluation_snapshots()?;

    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        baseline,
        &codexbar,
        &dispatcher,
    )?;
    let sent = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        justified.clone(),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(sent.sent_decisions.len(), 4);
    let simulated = store.load_state()?.ok_or("expected simulated state")?;

    for at in [
        "2026-12-15T14:31:59Z",
        "2026-12-15T14:32:00Z",
        "2026-12-15T15:02:00Z",
    ] {
        let unchanged = run_with_result(&store, at, justified.clone(), &codexbar, &dispatcher)?;
        assert_eq!(unchanged.counters.events_detected, 0);
        assert_eq!(unchanged.counters.wakeups, 0, "unexpected replay at {at}");
        assert!(unchanged.pending_decisions.is_empty());
        assert!(unchanged.sent_decisions.is_empty());
        let persisted = store.load_state()?.ok_or("expected simulated state")?;
        assert_eq!(persisted.decisions(), simulated.decisions());
    }

    let changed = run_with_result(
        &store,
        "2026-12-15T15:04:00Z",
        resolved,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(changed.counters.events_detected, 4);
    assert_eq!(changed.counters.decisions_obsoleted, 4);
    assert_eq!(changed.counters.wakeups, 1);
    assert_eq!(changed.sent_decisions.len(), 3);
    for id in &sent.sent_decisions {
        assert!(changed.obsoleted_decisions.contains(id));
        assert!(!changed.sent_decisions.contains(id));
    }

    let obsolete = run_with_result(
        &store,
        "2026-12-15T15:06:00Z",
        adapter_result(
            "2026-12-15T15:06:00Z",
            vec![
                PrBuilder::open(42, 'a', "2026-12-15T15:06:00Z")
                    .draft(true)
                    .build()?,
            ],
            Vec::new(),
            Vec::new(),
        )?,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(obsolete.counters.events_detected, 0);
    assert_eq!(obsolete.counters.decisions_obsoleted, 3);
    assert_eq!(obsolete.counters.wakeups, 0);
    let persisted = store.load_state()?.ok_or("expected obsolete state")?;
    assert!(persisted.decisions().is_empty());
    assert_eq!(persisted.history().len(), 7);
    assert!(
        persisted
            .history()
            .iter()
            .all(|decision| decision.status() == DecisionStatus::Obsolete)
    );
    assert!(dispatcher.batches().is_empty());
    assert!(!store.paths().handled_dir().exists());
    Ok(())
}

#[test]
fn pending_decisions_are_reevaluated_before_send_and_obsoleted_when_unjustified()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("reevaluate-before-send")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let [s0, s1, s2] = reevaluation_snapshots()?;

    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        s0,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    let pass2 = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        s1,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    assert_eq!(pass2.counters.events_detected, 4);
    assert_eq!(pass2.counters.decisions_created, 4);
    assert_eq!(pass2.counters.wakeups, 0);
    assert!(dispatcher.batches().is_empty());
    let old_pending_ids = pass2.pending_decisions;

    let pass3 = run_with_result(
        &store,
        "2026-12-15T14:05:00Z",
        s2,
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(pass3.counters.events_detected, 4);
    assert_eq!(pass3.counters.decisions_obsoleted, 4);
    assert_eq!(pass3.counters.decisions_created, 3);
    assert_eq!(pass3.counters.decisions_needed, 3);
    assert_eq!(pass3.counters.wakeups, 1);

    let batches = dispatcher.batches();
    let sent_batch = batches.first().ok_or("expected one wakeup batch")?;
    assert_eq!(batches.len(), 1);
    assert_eq!(sent_batch.route.agent, Agent::Codex);
    let sent_kinds: Vec<&str> = sent_batch
        .decisions
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(sent_kinds.len(), 3);
    assert!(sent_kinds.contains(&KIND_CI_PASSED));
    assert!(sent_kinds.contains(&KIND_PR_APPROVED));
    assert!(sent_kinds.contains(&KIND_PR_COMMENT));
    for obsolete_id in &old_pending_ids {
        assert!(!sent_batch.decisions.iter().any(|d| d.id() == obsolete_id));
    }

    let persisted = store.load_state()?.ok_or("expected state.json")?;
    let obsolete_kinds: Vec<&str> = persisted
        .history()
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(obsolete_kinds.len(), 4);
    assert!(obsolete_kinds.contains(&KIND_CI_FAILURE));
    assert!(obsolete_kinds.contains(&KIND_REVIEW_CHANGES_REQUESTED));
    assert!(obsolete_kinds.contains(&KIND_PR_COMMENT));
    assert!(obsolete_kinds.contains(&KIND_PR_TASK));
    assert!(
        persisted
            .history()
            .iter()
            .all(|d| d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}

fn draft_and_ticket_snapshots() -> Result<[AdapterResult; 3], Box<dyn Error>> {
    let s0 = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![
            PrBuilder::open(7, 'a', "2026-12-15T14:00:00Z")
                .ci(ci_running("ci-1", "build", 1, "2026-12-15T14:00:00Z")?)
                .build()?,
        ],
        vec![ticket("10", "open", "2026-12-15T13:50:00Z")?],
        Vec::new(),
    )?;
    let s1 = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            PrBuilder::open(7, 'a', "2026-12-15T14:02:00Z")
                .ci(ci_done(
                    "ci-1",
                    "build",
                    1,
                    CiConclusion::Success,
                    "2026-12-15T14:02:00Z",
                )?)
                .review(review(
                    "rev-app",
                    "bob",
                    ReviewDecision::Approved,
                    "2026-12-15T14:02:00Z",
                )?)
                .build()?,
        ],
        vec![ticket("10", "open", "2026-12-15T14:01:00Z")?],
        Vec::new(),
    )?;
    let s2 = adapter_result(
        "2026-12-15T14:05:00Z",
        vec![
            PrBuilder::open(7, 'a', "2026-12-15T14:05:00Z")
                .draft(true)
                .ci(ci_done(
                    "ci-1",
                    "build",
                    1,
                    CiConclusion::Success,
                    "2026-12-15T14:02:00Z",
                )?)
                .review(review(
                    "rev-app",
                    "bob",
                    ReviewDecision::Approved,
                    "2026-12-15T14:02:00Z",
                )?)
                .build()?,
        ],
        vec![ticket("10", "closed", "2026-12-15T14:04:00Z")?],
        Vec::new(),
    )?;
    Ok([s0, s1, s2])
}

#[test]
fn obsoletes_pending_decisions_on_pr_draft_ticket_close_and_preserves_unknown_kinds()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("obsolete-edge-cases")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let codexbar = StubCodexbar::all_unavailable();
    let dispatcher = DisabledWakeupDispatcher;
    let [s0, s1, s2] = draft_and_ticket_snapshots()?;

    let _ = run_with_result(&store, "2026-12-15T14:00:00Z", s0, &codexbar, &dispatcher)?;
    let pass2 = run_with_result(&store, "2026-12-15T14:02:00Z", s1, &codexbar, &dispatcher)?;
    assert_eq!(pass2.counters.decisions_created, 3);

    {
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("expected dry-run lock".into());
        };
        let mut state = lock.load_state()?.ok_or("expected state")?;
        let custom_event = ticket("10", "open", "2026-12-15T14:01:00Z")?.event_id();
        state.insert_pending_decision(DecisionRecord::new_pending(
            DecisionId::parse("declared-blocked-custom")?,
            DecisionKind::parse("declared_blocked")?,
            vec![custom_event],
            NonEmptyText::parse("Custom future decision kind")?,
            ts("2026-12-15T14:02:00Z")?,
        )?)?;
        lock.save_state(&state)?;
        lock.release()?;
    }

    let pass3 = run_with_result(&store, "2026-12-15T14:05:00Z", s2, &codexbar, &dispatcher)?;
    assert_eq!(pass3.counters.decisions_obsoleted, 3);
    assert_eq!(pass3.counters.decisions_created, 0);
    assert_eq!(pass3.counters.decisions_needed, 1);
    assert_eq!(
        pass3.pending_decisions,
        vec![DecisionId::parse("declared-blocked-custom")?]
    );

    let persisted = store.load_state()?.ok_or("expected dry-run state")?;
    let obsolete_kinds: Vec<&str> = persisted
        .history()
        .iter()
        .map(|d| d.kind().as_str())
        .collect();
    assert!(obsolete_kinds.contains(&KIND_CI_PASSED));
    assert!(obsolete_kinds.contains(&KIND_PR_APPROVED));
    assert!(obsolete_kinds.contains(&KIND_TICKET_UPDATE));
    Ok(())
}

fn switch_scenario_snapshots() -> Result<[AdapterResult; 4], Box<dyn Error>> {
    let s0 = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![
            PrBuilder::open(10, 'a', "2026-12-15T14:00:00Z")
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    1,
                    CiStatus::InProgress,
                    None,
                    "2026-12-15T14:00:00Z",
                )?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s1 = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            PrBuilder::open(10, 'a', "2026-12-15T14:02:00Z")
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    1,
                    CiStatus::Completed,
                    Some(CiConclusion::Failure),
                    "2026-12-15T14:02:00Z",
                )?)
                .comment(comment("c-sim-1", "alice", "2026-12-15T14:01:30Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s2 = adapter_result(
        "2026-12-15T14:04:00Z",
        vec![
            PrBuilder::open(10, 'a', "2026-12-15T14:04:00Z")
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    1,
                    CiStatus::Completed,
                    Some(CiConclusion::Failure),
                    "2026-12-15T14:02:00Z",
                )?)
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    2,
                    CiStatus::Completed,
                    Some(CiConclusion::Success),
                    "2026-12-15T14:03:30Z",
                )?)
                .comment(comment("c-sim-1", "alice", "2026-12-15T14:01:30Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s3 = adapter_result(
        "2026-12-15T14:06:00Z",
        vec![
            PrBuilder::open(10, 'a', "2026-12-15T14:06:00Z")
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    1,
                    CiStatus::Completed,
                    Some(CiConclusion::Failure),
                    "2026-12-15T14:02:00Z",
                )?)
                .ci(ci_run(
                    "ci-1",
                    "ci",
                    2,
                    CiStatus::Completed,
                    Some(CiConclusion::Success),
                    "2026-12-15T14:03:30Z",
                )?)
                .comment(comment("c-sim-1", "alice", "2026-12-15T14:01:30Z")?)
                .comment(comment("c-real-2", "bob", "2026-12-15T14:05:30Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    Ok([s0, s1, s2, s3])
}

#[test]
fn dry_run_then_switch_to_live_starts_from_current_snapshot_with_zero_simulated_decisions()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dry-run-then-switch")?;
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dry_dispatcher = RecordingDispatcher::accepting();
    let live_dispatcher = RecordingDispatcher::accepting();
    let [s0, s1, s2, s3] = switch_scenario_snapshots()?;

    let _ = run_pass(
        &dry_store,
        ts("2026-12-15T14:00:00Z")?,
        &herdr,
        &StubAdapter::ok(s0),
        &codexbar,
        &dry_dispatcher,
    )?;
    let dry_pass2 = run_pass(
        &dry_store,
        ts("2026-12-15T14:02:00Z")?,
        &herdr,
        &StubAdapter::ok(s1),
        &StubCodexbar::all_unavailable(),
        &dry_dispatcher,
    )?;
    assert_eq!(dry_pass2.counters.decisions_created, 2);
    let dry_pass3 = run_pass(
        &dry_store,
        ts("2026-12-15T14:04:00Z")?,
        &herdr,
        &StubAdapter::ok(s2.clone()),
        &codexbar,
        &dry_dispatcher,
    )?;
    assert_eq!(dry_pass3.counters.decisions_obsoleted, 1);
    assert_eq!(dry_pass3.counters.decisions_needed, 2);
    assert_eq!(dry_pass3.counters.wakeups, 1);
    assert_eq!(dry_pass3.sent_decisions.len(), 2);
    assert!(dry_dispatcher.batches().is_empty());
    assert!(!live_store.paths().state_file().exists());
    let dry_before_switch = dry_store.load_state()?.ok_or("expected dry-run state")?;

    let live_pass1 = run_pass(
        &live_store,
        ts("2026-12-15T14:04:00Z")?,
        &herdr,
        &StubAdapter::ok(s2),
        &codexbar,
        &live_dispatcher,
    )?;
    assert_eq!(live_pass1.mode, RunMode::Live);
    assert_eq!(live_pass1.status, RunStatus::BaselineInitialized);
    assert_eq!(live_pass1.counters.events_detected, 0);
    assert_eq!(live_pass1.counters.decisions_needed, 0);
    assert_eq!(live_pass1.counters.wakeups, 0);
    assert!(live_dispatcher.batches().is_empty());

    let live_state = live_store.load_state()?.ok_or("expected live state")?;
    assert!(live_state.decisions().is_empty());
    assert!(live_state.history().is_empty());
    assert!(live_store.list_handled_ids()?.is_empty());
    assert_eq!(
        live_state
            .adapter(AdapterId::Github)
            .and_then(|a| a.pull_requests().first())
            .map(|pr| pr.comments().len()),
        Some(1)
    );
    assert_eq!(dry_store.load_state()?, Some(dry_before_switch));

    let live_pass2 = run_pass(
        &live_store,
        ts("2026-12-15T14:06:00Z")?,
        &herdr,
        &StubAdapter::ok(s3),
        &codexbar,
        &live_dispatcher,
    )?;
    assert_eq!(live_pass2.status, RunStatus::Evaluated);
    assert_eq!(live_pass2.counters.events_detected, 1);
    assert_eq!(live_pass2.counters.decisions_created, 1);
    assert_eq!(live_pass2.counters.decisions_needed, 1);
    assert_eq!(live_pass2.counters.wakeups, 1);
    assert_eq!(
        live_pass2.new_events.first().map(ToString::to_string),
        Some("github:acme/service#10:comment=c-real-2".to_owned())
    );
    Ok(())
}

fn partial_pr1_snapshot(pr2: PullRequest) -> Result<AdapterResult, Box<dyn Error>> {
    let partial_err_pr1 = PartialError::new(
        PartialErrorScope::PullRequest {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(1)?,
        },
        Some(ErrorCode::parse(GRAPHQL_PARTIAL_CODE)?),
        NonEmptyText::parse("Transient GraphQL error on PR #1")?,
    );
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: ts("2026-12-15T14:04:00Z")?,
        api_consumption: consumption(500, "2026-12-15T15:00:00Z")?,
        pull_requests: vec![pr2],
        tickets: Vec::new(),
        partial_errors: vec![partial_err_pr1],
    })?)
}

#[test]
fn partial_errors_and_rate_limit_skip_preserve_state_and_defer_without_obsoleting()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("partial-and-rate-limit")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();

    let pr1_t0 = PrBuilder::open(1, 'a', "2026-12-15T14:00:00Z")
        .ci(ci_running("ci-1", "ci", 1, "2026-12-15T14:00:00Z")?)
        .build()?;
    let pr2_t0 = PrBuilder::open(2, 'b', "2026-12-15T14:00:00Z").build()?;
    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        adapter_result(
            "2026-12-15T14:00:00Z",
            vec![pr1_t0, pr2_t0],
            Vec::new(),
            Vec::new(),
        )?,
        &codexbar,
        &dispatcher,
    )?;

    let pr1_t1 = PrBuilder::open(1, 'a', "2026-12-15T14:02:00Z")
        .ci(ci_done(
            "ci-1",
            "ci",
            1,
            CiConclusion::Failure,
            "2026-12-15T14:02:00Z",
        )?)
        .build()?;
    let pr2_t1 = PrBuilder::open(2, 'b', "2026-12-15T14:02:00Z")
        .comment(comment("c-pr2", "alice", "2026-12-15T14:01:30Z")?)
        .build()?;
    let pass2 = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        adapter_result(
            "2026-12-15T14:02:00Z",
            vec![pr1_t1, pr2_t1.clone()],
            Vec::new(),
            Vec::new(),
        )?,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    assert_eq!(pass2.counters.decisions_created, 2);

    let pass3 = run_with_result(
        &store,
        "2026-12-15T14:04:00Z",
        partial_pr1_snapshot(pr2_t1)?,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(pass3.counters.decisions_obsoleted, 0);
    assert_eq!(pass3.counters.decisions_deferred, 1);
    assert_eq!(pass3.counters.decisions_needed, 1);
    assert_eq!(pass3.counters.wakeups, 1);
    assert_eq!(
        store.load_state()?.and_then(|s| s
            .adapter(AdapterId::Github)
            .map(|a| a.pull_requests().len())),
        Some(2)
    );

    let digest_config = DigestConfig::new(vec![GithubRepo::parse("acme/service")?])?;
    let gh_calls = Arc::new(AtomicUsize::new(0));
    let gh_source = GithubAdapterSource::new(
        digest_config,
        CountingTransport::new(Arc::clone(&gh_calls), GITHUB_COMPLETE_FIXTURE.to_owned()),
    );
    let pass4 = run_pass(
        &store,
        ts("2026-12-15T14:06:00Z")?,
        &herdr,
        &gh_source,
        &codexbar,
        &dispatcher,
    )?;
    assert!(pass4.rate_limit_skipped);
    assert_eq!(gh_calls.load(Ordering::SeqCst), 0);
    assert_eq!(pass4.counters.decisions_obsoleted, 0);
    assert_eq!(pass4.counters.decisions_deferred, 1);
    assert_eq!(pass4.counters.wakeups, 0);
    Ok(())
}

#[test]
fn failures_clock_regression_and_busy_lock_fail_closed_without_corrupting_state()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("fail-closed")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();

    let pr_t0 = PrBuilder::open(5, 'a', "2026-12-15T14:00:00Z").build()?;
    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        adapter_result("2026-12-15T14:00:00Z", vec![pr_t0], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;
    let baseline_bytes = fs::read(store.paths().state_file())?;
    let empty_t1 = adapter_result("2026-12-15T14:02:00Z", Vec::new(), Vec::new(), Vec::new())?;

    assert!(matches!(
        run_pass(
            &store,
            ts("2026-12-15T14:02:00Z")?,
            &StaticHerdr::failing("herdr unreachable"),
            &StubAdapter::ok(empty_t1.clone()),
            &codexbar,
            &dispatcher,
        ),
        Err(RunError::Herdr(_))
    ));
    for step in 0..3_u8 {
        let minute = 2 + step * 2;
        assert!(matches!(
            run_pass(
                &store,
                ts(&format!("2026-12-15T14:{minute:02}:00Z"))?,
                &herdr,
                &StubAdapter::failing(AdapterId::Github, "network unreachable"),
                &StubCodexbar::all_unavailable(),
                &dispatcher,
            ),
            Err(RunError::Digest(_))
        ));
    }
    assert!(matches!(
        run_pass(
            &store,
            ts("2026-12-15T13:59:00Z")?,
            &herdr,
            &StubAdapter::ok(empty_t1),
            &codexbar,
            &dispatcher,
        ),
        Err(RunError::ClockRegression { .. })
    ));
    assert_eq!(fs::read(store.paths().state_file())?, baseline_bytes);

    let RunLockAcquisition::Acquired(held_lock) = store.try_acquire_run_lock()? else {
        return Err("expected to hold run lock".into());
    };
    let busy_report = run_pass(
        &store,
        ts("2026-12-15T14:08:00Z")?,
        &StaticHerdr::failing("must not run while locked"),
        &StubAdapter::failing(AdapterId::Github, "must not run while locked"),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(busy_report.status, RunStatus::LockedBusy);
    held_lock.release()?;

    let pr_t4 = PrBuilder::open(5, 'a', "2026-12-15T14:10:00Z")
        .comment(comment("c-after-outage", "alice", "2026-12-15T14:09:00Z")?)
        .build()?;
    let failing_dispatcher = RecordingDispatcher::failing("HTTP 503");
    assert!(matches!(
        run_pass(
            &store,
            ts("2026-12-15T14:10:00Z")?,
            &herdr,
            &StubAdapter::ok(adapter_result(
                "2026-12-15T14:10:00Z",
                vec![pr_t4],
                Vec::new(),
                Vec::new(),
            )?),
            &codexbar,
            &failing_dispatcher,
        ),
        Err(RunError::WakeupDispatch { .. })
    ));
    let recovered = store.load_state()?.ok_or("expected persisted state")?;
    assert_eq!(
        recovered.decisions().first().map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    Ok(())
}

#[test]
fn cli_run_dry_run_and_live_switch_work_end_to_end_with_fake_binaries() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("cli-e2e")?;
    let (state_root, herdr_log, gh_fixture_file, path_env) = setup_fake_cli_env(tmp.path())?;

    let pass1_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--json",
            "--repo",
            "acme/service",
            "--repo",
            "acme/web",
            "--state-dir",
        ])
        .arg(&state_root)
        .env_clear()
        .env("HOME", tmp.path())
        .env("PATH", &path_env)
        .output()?;
    assert!(pass1_out.status.success());
    let report1: RunReport = serde_json::from_slice(&pass1_out.stdout)?;
    assert_eq!(report1.mode, RunMode::DryRun);
    assert_eq!(report1.status, RunStatus::BaselineInitialized);
    assert_eq!(report1.route.as_ref().map(|r| r.agent), Some(Agent::Codex));
    assert!(state_root.join("dry-run").join("state.json").exists());
    assert!(!state_root.join("state.json").exists());

    let mut modified_gh: serde_json::Value = serde_json::from_str(GITHUB_COMPLETE_FIXTURE)?;
    let comments = modified_gh
        .pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("expected comments array in fixture")?;
    comments.push(serde_json::json!({
        "id": "IC_NEW_DRY_RUN_COMMENT",
        "author": { "login": "reviewer" },
        "createdAt": "2026-12-15T14:05:00Z",
        "updatedAt": "2026-12-15T14:05:00Z"
    }));
    fs::write(&gh_fixture_file, serde_json::to_string(&modified_gh)?)?;

    let pass2_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--json",
            "--repo",
            "acme/service",
            "--repo",
            "acme/web",
            "--state-dir",
        ])
        .arg(&state_root)
        .env_clear()
        .env("HOME", tmp.path())
        .env("PATH", &path_env)
        .output()?;
    assert!(pass2_out.status.success());
    let report2: RunReport = serde_json::from_slice(&pass2_out.stdout)?;
    assert_eq!(report2.status, RunStatus::Evaluated);
    assert_eq!(report2.counters.events_detected, 1);
    assert_eq!(report2.counters.decisions_needed, 1);
    assert_eq!(report2.counters.wakeups, 0);
    assert!(!state_root.join("state.json").exists());

    let live_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--repo",
            "acme/service",
            "--repo",
            "acme/web",
            "--state-dir",
        ])
        .arg(&state_root)
        .env_clear()
        .env("HOME", tmp.path())
        .env("PATH", &path_env)
        .output()?;
    assert!(live_out.status.success());
    let summary = String::from_utf8(live_out.stdout)?;
    assert!(summary.contains("run [live baseline_initialized]"));
    assert!(summary.contains("wakeups=0"));

    let live_state = StateStore::new(&state_root, RunMode::Live)
        .load_state()?
        .ok_or("expected live state.json")?;
    assert!(live_state.decisions().is_empty());
    assert!(live_state.history().is_empty());
    for line in fs::read_to_string(&herdr_log)?.lines() {
        assert_eq!(line.trim(), "api snapshot");
    }

    let bad_timeout = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--timeout-secs",
            "0",
        ])
        .output()?;
    assert_eq!(bad_timeout.status.code(), Some(1));
    assert!(bad_timeout.stdout.is_empty());
    assert!(!bad_timeout.stderr.is_empty());
    Ok(())
}

#[test]
fn multiple_sources_observe_work_and_dispatch_only_personal_decisions() -> Result<(), Box<dyn Error>>
{
    use agent_supervisor::run::{RunPolicies, run_pass_with_sources};
    let tmp = TempDir::new("combined-dispatch")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let mut codexbar = StubCodexbar::codex_eligible();
    codexbar.usage.insert(Provider::Cursor, Ok(CommandOutput {
        exit_code: Some(0),
        stdout: r#"[{"provider":"cursor","usage":{"extraRateWindows":[{"id":"cursor-grok-bot","window":{"usedPercent":10}}]}}]"#.to_owned(),
        stderr: String::new(),
    }));
    let dispatcher = RecordingDispatcher::accepting();
    let policies = RunPolicies {
        planning: scheduling::policy(),
        ..RunPolicies::default()
    };
    let at = "2026-12-15T14:00:00Z";
    let github = StubAdapter::ok(adapter_result(at, Vec::new(), Vec::new(), Vec::new())?);
    let linear = StubAdapter::ok(linear_run_result(at, Vec::new())?);
    let _ = run_pass_with_sources(
        &store,
        ts(at)?,
        &herdr,
        &[&github, &linear],
        &codexbar,
        &dispatcher,
        &policies,
    )?;
    let at = "2026-12-15T14:02:00Z";
    let github = StubAdapter::ok(adapter_result(
        at,
        Vec::new(),
        vec![ticket("99", "open", at)?],
        Vec::new(),
    )?);
    let linear = StubAdapter::ok(linear_run_result(at, vec![linear_run_ticket(at)?])?);
    let report = run_pass_with_sources(
        &store,
        ts(at)?,
        &herdr,
        &[&github, &linear],
        &codexbar,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.counters.events_detected, 2);
    assert_eq!(report.counters.wakeups, 1);
    let batches = dispatcher.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches.first().ok_or("batch")?.decisions.len(), 1);
    let at = "2026-12-15T14:04:00Z";
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let state = lock.load_state()?.ok_or("state")?;
    let linear_decision = state
        .decisions()
        .iter()
        .find(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| event.to_string().starts_with("linear:"))
        })
        .ok_or("Linear decision")?
        .id()
        .clone();
    assert_eq!(
        state
            .active_decision(&linear_decision)
            .ok_or("Linear observation")?
            .status(),
        DecisionStatus::Pending
    );
    lock.save_state(&state)?;
    lock.release()?;
    let report = run_pass_with_sources(
        &store,
        ts(at)?,
        &herdr,
        &[&github],
        &codexbar,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.counters.decisions_deferred, 1);
    assert!(report.obsoleted_decisions.is_empty());
    assert_eq!(report.counters.events_detected, 0);
    assert_eq!(report.counters.wakeups, 0);
    assert_eq!(dispatcher.batches().len(), 1);
    Ok(())
}

fn linear_run_ticket(at: &str) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        scheduling: agent_supervisor::plan::SchedulingMetadata {
            author: Some("acme-user".into()),
            structured: true,
            complete: true,
            ..Default::default()
        },
        has_open_pull_request: false,
        tracker: Tracker::Linear,
        id: ExternalId::parse("linear-42")?,
        key: TicketKey::parse("ENG-42")?,
        title: NonEmptyText::parse("Handle work")?,
        state: TicketState::parse("started")?,
        updated_at: ts(at)?,
        coordinator: None,
        comments: Vec::new(),
    })?)
}

fn linear_run_result(at: &str, tickets: Vec<Ticket>) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: ts(at)?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 1, None, None, None)?,
        pull_requests: Vec::new(),
        tickets,
        partial_errors: Vec::new(),
    })?)
}

#[test]
fn all_open_personal_issues_are_queued_and_in_progress_work_is_not_launched_twice()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("all-personal-issues")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = "2026-12-15T14:00:00Z";
    let make_ticket = |id: &str, linked: bool| -> Result<Ticket, Box<dyn Error>> {
        Ok(Ticket::new(TicketInput {
            scheduling: agent_supervisor::plan::SchedulingMetadata {
                author: Some("acme-user".into()),
                structured: true,
                complete: true,
                ..Default::default()
            },
            tracker: Tracker::GithubIssues,
            id: ExternalId::parse(id)?,
            key: TicketKey::parse(format!("acme-corp/service#{id}"))?,
            title: NonEmptyText::parse("Unlabelled open issue")?,
            state: TicketState::parse("open")?,
            updated_at: ts(at)?,
            coordinator: None,
            has_open_pull_request: linked,
            comments: Vec::new(),
        })?)
    };
    let snapshot = adapter_result(
        at,
        Vec::new(),
        vec![make_ticket("11", false)?, make_ticket("12", true)?],
        Vec::new(),
    )?;
    let dispatcher = RecordingDispatcher::accepting();
    let baseline = run_with_result(
        &store,
        at,
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    let state = store.load_state()?.ok_or("state")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.summary().as_str().contains("acme-corp/service#11"))
    );
    let sent = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(sent.sent_decisions.len(), 1);
    let repeated = run_with_result(
        &store,
        "2026-12-15T14:14:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(repeated.counters.wakeups, 0);
    assert_eq!(dispatcher.batches().len(), 1);
    let id = sent.sent_decisions.first().ok_or("sent issue")?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state.mark_decision_handled(id, ts("2026-12-15T14:15:00Z")?, None, None)?;
    lock.save_state(&state)?;
    lock.release()?;
    let next = run_with_result(
        &store,
        "2026-12-15T14:16:00Z",
        snapshot,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    assert_eq!(next.created_decisions.len(), 1);
    assert_ne!(next.created_decisions.first(), Some(id));
    let observations: serde_json::Value =
        serde_json::from_slice(&fs::read(tmp.path().join("observations.json"))?)?;
    assert!(
        observations
            .get("queue")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|queue| queue.len() == 2)
    );
    Ok(())
}

#[test]
fn pause_ignore_relaunch_and_observation_write_failure_preserve_delivery_guards()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("operator-controls")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    agent_supervisor::control::set_paused(store.paths(), true)?;
    let report = run_pass(
        &store,
        ts("2026-12-15T14:00:00Z")?,
        &StaticHerdr::failing("must not collect"),
        &StubAdapter::failing(AdapterId::Github, "must not collect"),
        &StubCodexbar::all_unavailable(),
        &RecordingDispatcher::failing("must not dispatch"),
    )?;
    assert_eq!(report.status, RunStatus::Paused);
    assert!(!store.paths().state_file().exists());
    agent_supervisor::control::set_paused(store.paths(), false)?;
    let dispatcher = RecordingDispatcher::accepting();
    let pr = PrBuilder::open(42, 'a', "2026-12-15T14:02:00Z").build()?;
    let _ = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        adapter_result("2026-12-15T14:02:00Z", vec![pr], Vec::new(), Vec::new())?,
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    let pr = PrBuilder::open(42, 'a', "2026-12-15T14:04:00Z")
        .comment(comment("new", "alice", "2026-12-15T14:04:00Z")?)
        .build()?;
    let snapshot = adapter_result("2026-12-15T14:04:00Z", vec![pr], Vec::new(), Vec::new())?;
    let pending = run_with_result(
        &store,
        "2026-12-15T14:04:00Z",
        snapshot.clone(),
        &StubCodexbar::all_unavailable(),
        &dispatcher,
    )?;
    let id = pending.pending_decisions.first().ok_or("pending")?;
    agent_supervisor::control::ignore(&store, id)?;
    let ignored = run_with_result(
        &store,
        "2026-12-15T14:06:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(ignored.counters.wakeups, 0);
    assert_eq!(
        store
            .load_state()?
            .ok_or("state")?
            .historical_decision(id)
            .ok_or("ignored")?
            .status(),
        DecisionStatus::Obsolete
    );
    agent_supervisor::control::relaunch(&store, id, &ts("2026-12-15T14:07:00Z")?)?;
    fs::remove_file(tmp.path().join("observations.json"))?;
    fs::create_dir(tmp.path().join("observations.json"))?;
    let relaunched = run_with_result(
        &store,
        "2026-12-15T14:08:00Z",
        snapshot,
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(relaunched.counters.wakeups, 1);
    assert_eq!(dispatcher.batches().len(), 1);
    Ok(())
}

#[test]
fn an_existing_personal_issue_session_defers_launch_until_the_session_ends()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("existing-session")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let mut raw = serde_json::to_value(StaticHerdr::ok()?.read_snapshot()?)?;
    raw.as_object_mut().ok_or("snapshot")?.insert(
        "active_issue_sessions".into(),
        serde_json::json!(["acme-corp/service#11"]),
    );
    let herdr = StaticHerdr {
        snapshot: Ok(serde_json::from_value(raw)?),
    };
    let snapshot = adapter_result(
        "2026-12-15T14:00:00Z",
        Vec::new(),
        vec![Ticket::new(TicketInput {
            scheduling: agent_supervisor::plan::SchedulingMetadata {
                author: Some("acme-user".into()),
                structured: true,
                complete: true,
                ..Default::default()
            },
            tracker: Tracker::GithubIssues,
            id: ExternalId::parse("11")?,
            key: TicketKey::parse("acme-corp/service#11")?,
            title: NonEmptyText::parse("Open issue")?,
            state: TicketState::parse("open")?,
            updated_at: ts("2026-12-15T14:00:00Z")?,
            coordinator: None,
            has_open_pull_request: false,
            comments: Vec::new(),
        })?],
        Vec::new(),
    )?;
    for minute in [0, 2] {
        let report = run_pass(
            &store,
            ts(&format!("2026-12-15T14:{minute:02}:00Z"))?,
            &herdr,
            &StubAdapter::ok(snapshot.clone()),
            &StubCodexbar::codex_eligible(),
            &dispatcher,
        )?;
        assert!(report.created_decisions.is_empty());
        assert_eq!(report.counters.wakeups, 0);
    }
    assert!(dispatcher.batches().is_empty());
    let ended = run_pass(
        &store,
        ts("2026-12-15T14:04:00Z")?,
        &StaticHerdr::ok()?,
        &StubAdapter::ok(snapshot),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(ended.created_decisions.len(), 1);
    assert_eq!(ended.counters.wakeups, 1);
    Ok(())
}

#[test]
fn health_keeps_http_status_but_never_copies_raw_error_bodies() -> Result<(), Box<dyn Error>> {
    struct Unauthorized;
    impl AdapterSource for Unauthorized {
        fn adapter_id(&self) -> AdapterId {
            AdapterId::Github
        }
        fn collect(
            &self,
            _: Option<&ApiConsumption>,
            _: Timestamp,
        ) -> Result<AdapterResult, RunError> {
            Err(RunError::Digest(DigestError::HttpStatus {
                status: 401,
                body: "synthetic-private-diagnostic".to_owned(),
            }))
        }
    }
    let tmp = TempDir::new("health-errors")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    assert!(
        run_pass(
            &store,
            ts("2026-12-15T14:00:00Z")?,
            &StaticHerdr::ok()?,
            &Unauthorized,
            &StubCodexbar::all_unavailable(),
            &RecordingDispatcher::accepting()
        )
        .is_err()
    );
    let observed = fs::read_to_string(tmp.path().join("observations.json"))?;
    assert!(observed.contains("http_401"));
    assert!(!observed.contains("synthetic-private-diagnostic"));
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(tmp.path())
        .env_clear()
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("http_401"));
    Ok(())
}

#[test]
fn operator_requests_keep_active_and_expired_leases_intact() -> Result<(), Box<dyn Error>> {
    use agent_supervisor::claims::{ClaimStore, ExecutionId, ManualClock};
    let tmp = TempDir::new("operator-lease")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let initial = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![PrBuilder::open(42, 'a', "2026-12-15T14:00:00Z").build()?],
        Vec::new(),
        Vec::new(),
    )?;
    let _ = run_with_result(
        &store,
        "2026-12-15T14:00:00Z",
        initial,
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    let snapshot = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            PrBuilder::open(42, 'a', "2026-12-15T14:02:00Z")
                .comment(comment("new", "alice", "2026-12-15T14:02:00Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let sent = run_with_result(
        &store,
        "2026-12-15T14:02:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    let id = sent.sent_decisions.first().ok_or("sent")?;
    let state = store.load_state()?.ok_or("state")?;
    let decision = state.find_decision(id).ok_or("decision")?;
    let claims = ClaimStore::from_store(&store);
    let _ = claims.try_acquire_for_decision(
        decision,
        &ExecutionId::parse("neutral-session")?,
        &ManualClock::new(ts("2026-12-15T14:03:00Z")?),
    )?;
    let lease = fs::read(store.paths().claim_path(id))?;
    agent_supervisor::control::ignore(&store, id)?;
    agent_supervisor::control::ignore(&store, id)?;
    fs::write(tmp.path().join("ignored/.request-partial"), b"[")?;
    let ignored = run_with_result(
        &store,
        "2026-12-15T14:04:00Z",
        snapshot.clone(),
        &StubCodexbar::codex_eligible(),
        &dispatcher,
    )?;
    assert_eq!(ignored.counters.wakeups, 0);
    assert_eq!(fs::read(store.paths().claim_path(id))?, lease);
    assert_eq!(
        store
            .load_state()?
            .ok_or("state")?
            .find_decision(id)
            .ok_or("decision")?
            .status(),
        DecisionStatus::Sent
    );
    agent_supervisor::control::relaunch(&store, id, &ts("2026-12-15T14:04:00Z")?)?;
    agent_supervisor::control::relaunch(&store, id, &ts("2026-12-15T14:04:00Z")?)?;
    assert!(agent_supervisor::control::relaunch(&store, id, &ts("2026-12-15T14:04:01Z")?).is_err());
    assert_eq!(
        fs::read_to_string(tmp.path().join("relaunch").join(id.as_str()))?,
        "2026-12-15T14:04:00Z"
    );
    fs::write(tmp.path().join("relaunch/.request-partial"), b"2026-")?;
    for at in ["2026-12-15T14:05:00Z", "2026-12-15T14:35:00Z"] {
        let report = run_with_result(
            &store,
            at,
            snapshot.clone(),
            &StubCodexbar::codex_eligible(),
            &dispatcher,
        )?;
        assert_eq!(report.counters.wakeups, 0);
        assert_eq!(fs::read(store.paths().claim_path(id))?, lease);
        assert!(tmp.path().join("relaunch").join(id.as_str()).exists());
    }
    assert_eq!(dispatcher.batches().len(), 1);
    Ok(())
}

#[test]
fn cancelled_ci_observation_records_why_no_decision_was_created() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("cancelled-ci-observation")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let before = "2026-12-15T14:00:00Z";
    let after = "2026-12-15T14:02:00Z";
    let running = PrBuilder::open(42, 'a', before)
        .ci(ci_running("check", "CI", 1, before)?)
        .build()?;
    let cancelled = PrBuilder::open(42, 'a', after)
        .ci(ci_done("check", "CI", 1, CiConclusion::Cancelled, after)?)
        .build()?;
    run_with_result(
        &store,
        before,
        adapter_result(before, vec![running], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;
    let report = run_with_result(
        &store,
        after,
        adapter_result(after, vec![cancelled], Vec::new(), Vec::new())?,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(report.counters.events_detected, 1);
    assert!(report.created_decisions.is_empty());
    assert_eq!(report.counters.wakeups, 0);
    let event = report
        .new_events
        .first()
        .ok_or("cancelled event")?
        .to_string();
    let observations: serde_json::Value = serde_json::from_slice(&fs::read(
        store.paths().state_dir().join("observations.json"),
    )?)?;
    let reasons = observations
        .pointer("/passes/1/event_reasons")
        .ok_or("evaluation reasons")?;
    assert_eq!(
        reasons.get(event).and_then(serde_json::Value::as_str),
        Some("CI conclusion does not require a decision")
    );
    Ok(())
}
