#[path = "../../../tests/support/planning.rs"]
#[expect(
    dead_code,
    reason = "integration suites use different scheduling entry points"
)]
mod scheduling;
use scheduling::{run_pass, run_pass_with_blocked_config};

use std::{
    collections::HashMap,
    env,
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, Comment, CommitSha, ConsumptionUnit, ErrorCode, ExternalId, Forge, NonEmptyText,
    PartialError, PartialErrorScope, PullRequest, PullRequestInput, PullRequestNumber,
    PullRequestState, PullRequestTask, RepositoryId, Review, ReviewDecision, SCHEMA_VERSION,
    TaskState, Timestamp,
};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrError, HerdrId, HerdrSnapshot,
    HerdrSnapshotInput, SnapshotCounters,
};
use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use agent_supervisor_runtime::run::{
    AdapterSource, BLOCKED_STATE_FILE_NAME, BlockedConfig, BlockedTracker, BlockedTrackerState,
    DEFAULT_BLOCKED_THRESHOLD, DEFAULT_BLOCKED_THRESHOLD_SECS, DisabledWakeupDispatcher,
    HerdrSource, KIND_DECLARED_BLOCKED, RunError, RunReport, RunStatus, WakeupBatch,
    WakeupDispatcher, WakeupOutcome, WorkKey, WorkObservation, read_blocked_state,
};
use agent_supervisor_store::claims::{ClaimNumber, ClaimStore, Clock, ExecutionId, ManualClock};
use agent_supervisor_store::store::{DecisionStatus, RunLockAcquisition, RunMode, StateStore};
use serde_json::json;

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
            "agent-supervisor-blocked-{prefix}-{}-{seq}",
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

struct StubHerdr {
    snapshot: HerdrSnapshot,
}

impl StubHerdr {
    const fn new(snapshot: HerdrSnapshot) -> Self {
        Self { snapshot }
    }
}

impl HerdrSource for StubHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }
}

struct StubAdapter {
    result: AdapterResult,
}

impl StubAdapter {
    const fn new(result: AdapterResult) -> Self {
        Self { result }
    }
}

impl AdapterSource for StubAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.result.adapter()
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.result.clone())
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

struct RecordingDispatcher {
    batches: Mutex<Vec<WakeupBatch>>,
}

impl RecordingDispatcher {
    const fn accepting() -> Self {
        Self {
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
        Ok(WakeupOutcome::Sent)
    }
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn sha(ch: char) -> Result<CommitSha, Box<dyn Error>> {
    Ok(CommitSha::parse(
        std::iter::repeat_n(ch, 40).collect::<String>(),
    )?)
}

struct AgentSpec<'a> {
    terminal_id: &'a str,
    pane_id: &'a str,
    agent_name: Option<&'a str>,
    status: AgentStatus,
    state_change_seq: u64,
    completion_seq: Option<u64>,
    focused: bool,
    revision: u64,
}

fn make_agent(spec: &AgentSpec<'_>) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(spec.terminal_id)?,
        issue_key: None,
        repository: Some(RepositoryId::parse("acme/service")?),
        workspace_id: HerdrId::parse("w1")?,
        tab_id: HerdrId::parse("w1:t1")?,
        pane_id: HerdrId::parse(spec.pane_id)?,
        agent: match spec.agent_name {
            Some(name) => Some(NonEmptyText::parse(name)?),
            None => None,
        },
        status: spec.status,
        focused: spec.focused,
        revision: spec.revision,
        state_change_seq: spec.state_change_seq,
        completion_seq: spec.completion_seq,
    }))
}

fn herdr_snapshot(agents: Vec<AgentSnapshot>) -> Result<HerdrSnapshot, Box<dyn Error>> {
    let mut idle: u64 = 0;
    let mut working: u64 = 0;
    let mut blocked: u64 = 0;
    let mut done: u64 = 0;
    let mut unknown: u64 = 0;
    let mut workspaces = std::collections::BTreeSet::new();
    let mut tabs = std::collections::BTreeSet::new();
    for agent in &agents {
        workspaces.insert(agent.workspace_id());
        tabs.insert(agent.tab_id());
        match agent.status() {
            AgentStatus::Idle => idle = idle.saturating_add(1),
            AgentStatus::Working => working = working.saturating_add(1),
            AgentStatus::Blocked => blocked = blocked.saturating_add(1),
            AgentStatus::Done => done = done.saturating_add(1),
            AgentStatus::Unknown => unknown = unknown.saturating_add(1),
        }
    }
    let count = u64::try_from(agents.len())?;
    let workspace_count = u64::try_from(workspaces.len())?.max(1);
    let tab_count = u64::try_from(tabs.len())?.max(1);
    let protocol = NonZeroU32::new(22).ok_or("non-zero protocol")?;
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: SnapshotCounters {
            workspaces: workspace_count,
            tabs: tab_count,
            panes: count.max(1),
            agents: count,
            idle,
            working,
            blocked,
            done,
            unknown,
        },
        agents,
    })?)
}

struct PrBuilder {
    number: u64,
    title: String,
    state: PullRequestState,
    head: char,
    updated_at: String,
    ci_runs: Vec<CiRun>,
    reviews: Vec<Review>,
    comments: Vec<Comment>,
    tasks: Vec<PullRequestTask>,
}

impl PrBuilder {
    fn open(number: u64, head: char, updated_at: &str) -> Self {
        Self {
            number,
            title: format!("PR #{number}"),
            state: PullRequestState::Open,
            head,
            updated_at: updated_at.to_owned(),
            ci_runs: Vec::new(),
            reviews: Vec::new(),
            comments: Vec::new(),
            tasks: Vec::new(),
        }
    }

    fn title(mut self, title: &str) -> Self {
        title.clone_into(&mut self.title);
        self
    }

    const fn state(mut self, state: PullRequestState) -> Self {
        self.state = state;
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

    fn task(mut self, task: PullRequestTask) -> Self {
        self.tasks.push(task);
        self
    }

    fn build(self) -> Result<PullRequest, Box<dyn Error>> {
        Ok(PullRequest::new(PullRequestInput {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(self.number)?,
            title: NonEmptyText::parse(self.title)?,
            source_branch: None,
            state: self.state,
            is_draft: false,
            head_sha: sha(self.head)?,
            author: ActorId::parse("seb")?,
            updated_at: ts(&self.updated_at)?,
            ci_runs: self.ci_runs,
            reviews: self.reviews,
            requested_reviewers: None,
            review_viewer: None,
            comments: self.comments,
            threads: Vec::new(),
            tasks: self.tasks,
        })?)
    }
}

fn ci_run(
    id: &str,
    name: &str,
    attempt: u32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    updated_at: Option<&str>,
) -> Result<CiRun, Box<dyn Error>> {
    let stamp = match updated_at {
        Some(raw) => Some(ts(raw)?),
        None => None,
    };
    Ok(CiRun::new(
        ExternalId::parse(id)?,
        NonEmptyText::parse(name)?,
        attempt,
        status,
        conclusion,
        stamp,
    )?)
}

fn review(
    id: &str,
    author: &str,
    decision: ReviewDecision,
    at: Option<&str>,
) -> Result<Review, Box<dyn Error>> {
    let stamp = match at {
        Some(raw) => Some(ts(raw)?),
        None => None,
    };
    Ok(Review::new(
        ExternalId::parse(id)?,
        ActorId::parse(author)?,
        decision,
        stamp,
    )?)
}

fn adapter_result(
    collected_at: Timestamp,
    pull_requests: Vec<PullRequest>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            10,
            Some(4900),
            Some(5000),
            Some(ts("2026-12-16T23:00:00Z")?),
        )?,
        pull_requests,
        tickets: Vec::new(),
        partial_errors,
    })?)
}

fn run_pr_pass(
    store: &StateStore,
    at: Timestamp,
    herdr: &HerdrSnapshot,
    prs: Vec<PullRequest>,
    partial_errors: Vec<PartialError>,
    config: BlockedConfig,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, Box<dyn Error>> {
    let codexbar = StubCodexbar {
        usage: HashMap::new(),
        guard: HashMap::new(),
    };
    Ok(run_pass_with_blocked_config(
        store,
        at.clone(),
        &StubHerdr::new(herdr.clone()),
        &StubAdapter::new(adapter_result(at, prs, partial_errors)?),
        &codexbar,
        dispatcher,
        config,
    )?)
}

#[path = "blocked/progress.rs"]
mod progress;

#[path = "blocked/recovery.rs"]
mod recovery;

#[path = "blocked/validation.rs"]
mod validation;

#[path = "blocked/scoping.rs"]
mod scoping;

#[path = "blocked/retirement.rs"]
mod retirement;
