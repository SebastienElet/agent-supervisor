#[path = "../../../tests/support/planning.rs"]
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
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use agent_supervisor_collect::github::{
    DigestConfig, DigestError, GRAPHQL_PARTIAL_CODE, GithubRepo, GraphqlRequest, GraphqlTransport,
    RawGraphqlResponse,
};
use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, Comment, CommentThread, CommitSha, ConsumptionUnit, ErrorCode, ExternalId, Forge,
    NonEmptyText, PartialError, PartialErrorScope, PullRequest, PullRequestInput,
    PullRequestNumber, PullRequestState, PullRequestTask, RepositoryId, Review, ReviewDecision,
    SCHEMA_VERSION, TaskState, ThreadStatus, Ticket, TicketInput, TicketKey, TicketState,
    Timestamp, Tracker,
};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_process::route::{
    Agent, CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use agent_supervisor_runtime::run::{
    AdapterSource, DisabledWakeupDispatcher, GithubAdapterSource, HerdrSource, KIND_CI_FAILURE,
    KIND_CI_PASSED, KIND_PR_APPROVED, KIND_PR_COMMENT, KIND_PR_TASK, KIND_REVIEW_CHANGES_REQUESTED,
    KIND_TICKET_UPDATE, RunError, RunReport, RunStatus, WakeupBatch, WakeupDispatcher,
    WakeupOutcome,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, RunLockAcquisition, RunMode,
    StateStore,
};

const HERDR_EMPTY_FIXTURE: &str =
    include_str!("../../../tests/fixtures/herdr/snapshot_no_agents.json");
const GITHUB_COMPLETE_FIXTURE: &str =
    include_str!("../../../tests/fixtures/github_graphql_complete.json");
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
            source_branch: None,
            destination_branch: None,
            state: PullRequestState::Open,
            is_draft: self.is_draft,
            head_sha: CommitSha::parse(std::iter::repeat_n(self.head, 40).collect::<String>())?,
            author: ActorId::parse("seb")?,
            updated_at: ts(&self.updated_at)?,
            ci_runs: self.ci_runs,
            reviews: self.reviews,
            requested_reviewers: None,
            review_viewer: None,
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
        scheduling: agent_supervisor_planning::SchedulingMetadata {
            author: Some("acme-user".into()),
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

#[path = "run/dry_run.rs"]
mod dry_run;

#[path = "run/transitions.rs"]
mod transitions;

#[path = "run/failures.rs"]
mod failures;

#[path = "run/personal.rs"]
mod personal;

#[path = "run/observations.rs"]
mod observations;
