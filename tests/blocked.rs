#[path = "support/planning.rs"]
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
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agent_supervisor::{
    claims::{ClaimNumber, ClaimStore, Clock, ExecutionId, ManualClock},
    herdr::{
        AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrError, HerdrId, HerdrSnapshot,
        HerdrSnapshotInput, SnapshotCounters,
    },
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
    run::{
        AdapterSource, BLOCKED_STATE_FILE_NAME, BlockedConfig, BlockedTracker, BlockedTrackerState,
        DEFAULT_BLOCKED_THRESHOLD, DEFAULT_BLOCKED_THRESHOLD_SECS, DisabledWakeupDispatcher,
        HerdrSource, KIND_DECLARED_BLOCKED, RunError, RunReport, RunStatus, WakeupBatch,
        WakeupDispatcher, WakeupOutcome, WorkKey, WorkObservation,
    },
    state::{
        ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
        CiStatus, Comment, CommitSha, ConsumptionUnit, ErrorCode, ExternalId, Forge, NonEmptyText,
        PartialError, PartialErrorScope, PullRequest, PullRequestInput, PullRequestNumber,
        PullRequestState, PullRequestTask, RepositoryId, Review, ReviewDecision, SCHEMA_VERSION,
        TaskState, Timestamp,
    },
    store::{DecisionStatus, RunLockAcquisition, RunMode, StateStore},
};
use serde_json::json;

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
    for agent in &agents {
        match agent.status() {
            AgentStatus::Idle => idle = idle.saturating_add(1),
            AgentStatus::Working => working = working.saturating_add(1),
            AgentStatus::Blocked => blocked = blocked.saturating_add(1),
            AgentStatus::Done => done = done.saturating_add(1),
            AgentStatus::Unknown => unknown = unknown.saturating_add(1),
        }
    }
    let count = u64::try_from(agents.len())?;
    let protocol = NonZeroU32::new(22).ok_or("non-zero protocol")?;
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: SnapshotCounters {
            workspaces: 1,
            tabs: 1,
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
            state: self.state,
            is_draft: false,
            head_sha: sha(self.head)?,
            author: ActorId::parse("seb")?,
            updated_at: ts(&self.updated_at)?,
            ci_runs: self.ci_runs,
            reviews: self.reviews,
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

#[test]
fn default_threshold_is_three_hours_and_config_is_adjustable_with_strict_validation()
-> Result<(), Box<dyn Error>> {
    assert_eq!(DEFAULT_BLOCKED_THRESHOLD_SECS, 10_800);
    assert_eq!(DEFAULT_BLOCKED_THRESHOLD, Duration::from_hours(3));
    assert_eq!(
        BlockedConfig::default().threshold(),
        DEFAULT_BLOCKED_THRESHOLD
    );
    assert!(matches!(
        BlockedConfig::new(Duration::ZERO),
        Err(RunError::InvalidConfig { .. })
    ));
    assert!(matches!(
        BlockedConfig::from_secs(0),
        Err(RunError::InvalidConfig { .. })
    ));

    let custom_config = BlockedConfig::from_secs(45 * 60)?;
    assert_eq!(custom_config.threshold(), Duration::from_mins(45));

    let tmp = TempDir::new("custom-threshold")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-31T23:30:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let pr = PrBuilder::open(11, 'a', "2026-12-31T23:30:00Z").build()?;

    let baseline = run_pr_pass(
        &store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        custom_config,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert_eq!(baseline.counters.decisions_created, 0);

    let before_threshold = clock.advance(Duration::from_secs(45 * 60 - 1))?;
    let p_before = run_pr_pass(
        &store,
        before_threshold,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        custom_config,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_before.counters.decisions_created, 0);
    assert_eq!(p_before.counters.decisions_needed, 0);

    let exact_year_rollover = clock.advance(Duration::from_secs(1))?;
    assert_eq!(exact_year_rollover.as_str(), "2027-01-01T00:15:00Z");
    let p_exact = run_pr_pass(
        &store,
        exact_year_rollover,
        &empty_herdr,
        vec![pr],
        Vec::new(),
        custom_config,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_exact.counters.decisions_created, 1);
    assert_eq!(p_exact.counters.decisions_needed, 1);

    let persisted = store.load_state()?.ok_or("expected dry-run state")?;
    assert_eq!(persisted.decisions().len(), 1);
    assert_eq!(
        persisted.decisions().first().map(|d| d.kind().as_str()),
        Some(KIND_DECLARED_BLOCKED)
    );
    Ok(())
}

fn claim_sent_decisions(
    store: &StateStore,
    decision_ids: &[agent_supervisor::store::DecisionId],
    clock: &ManualClock,
) -> Result<(), Box<dyn Error>> {
    let claims = ClaimStore::from_store(store);
    let exec_id = ExecutionId::parse("blocked-test-routine")?;
    for decision_id in decision_ids {
        let _ = claims.try_acquire(decision_id, ClaimNumber::first(), &exec_id, clock)?;
    }
    Ok(())
}

#[test]
fn declares_blocked_at_exact_three_hour_boundary_and_emits_only_once_while_unchanged()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("exact-3h-once")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let agent = make_agent(&AgentSpec {
        terminal_id: "term_0004",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 10,
        completion_seq: None,
        focused: true,
        revision: 1,
    })?;
    let herdr = herdr_snapshot(vec![agent])?;
    let pr = PrBuilder::open(42, 'a', "2026-12-16T08:00:00Z").build()?;
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();

    let p0 = run_pass(
        &store,
        clock.now()?,
        &StubHerdr::new(herdr.clone()),
        &StubAdapter::new(adapter_result(clock.now()?, vec![pr.clone()], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p0.status, RunStatus::BaselineInitialized);

    let t_before = clock.advance(Duration::from_secs(3 * 3600 - 1))?;
    let p1 = run_pass(
        &store,
        t_before.clone(),
        &StubHerdr::new(herdr.clone()),
        &StubAdapter::new(adapter_result(t_before, vec![pr.clone()], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 0);
    assert_eq!(p1.counters.wakeups, 0);

    let t_exact = clock.advance(Duration::from_secs(1))?;
    let p2 = run_pass(
        &store,
        t_exact.clone(),
        &StubHerdr::new(herdr.clone()),
        &StubAdapter::new(adapter_result(t_exact, vec![pr.clone()], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p2.counters.events_detected, 0);
    assert_eq!(p2.counters.decisions_created, 2);
    assert_eq!(p2.counters.decisions_needed, 2);
    assert_eq!(p2.counters.wakeups, 1);
    assert_eq!(p2.sent_decisions.len(), 2);
    assert_eq!(p2.pending_decisions.len(), 0);
    assert_eq!(dispatcher.batches().len(), 1);
    claim_sent_decisions(&store, &p2.sent_decisions, &clock)?;

    let t_later = clock.advance(Duration::from_hours(3))?;
    let p3 = run_pass(
        &store,
        t_later.clone(),
        &StubHerdr::new(herdr.clone()),
        &StubAdapter::new(adapter_result(t_later, vec![pr.clone()], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p3.counters.decisions_created, 0);
    assert_eq!(p3.counters.decisions_needed, 0);
    assert_eq!(p3.counters.wakeups, 0);

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected live lock".into());
    };
    let mut state = lock.load_state()?.ok_or("expected state")?;
    let handled_at = clock.advance(Duration::from_mins(1))?;
    for decision_id in &p2.sent_decisions {
        state.mark_decision_handled(decision_id, handled_at.clone(), None, None)?;
    }
    lock.save_state(&state)?;
    lock.release()?;

    let t_after_handled = clock.advance(Duration::from_hours(4))?;
    let p4 = run_pass(
        &store,
        t_after_handled.clone(),
        &StubHerdr::new(herdr),
        &StubAdapter::new(adapter_result(t_after_handled, vec![pr], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(p4.counters.decisions_created, 0);
    assert_eq!(p4.counters.decisions_needed, 0);
    assert_eq!(p4.counters.wakeups, 0);

    let persisted = store.load_state()?.ok_or("expected state")?;
    assert_eq!(persisted.decisions().len(), 0);
    assert_eq!(persisted.history().len(), 2);
    assert!(
        persisted
            .history()
            .iter()
            .all(|d| d.status() == DecisionStatus::Handled)
    );
    Ok(())
}

fn observe_combined_none(
    tracker: &mut BlockedTracker,
    clock: &ManualClock,
    pr: &PullRequest,
    agent: &AgentSnapshot,
) -> Result<(), Box<dyn Error>> {
    let eval = tracker.evaluate_with_clock(
        clock,
        vec![WorkObservation::from_pull_request_and_agent(pr, agent)],
        |_| false,
        |_| None,
    )?;
    assert!(eval.new_decisions.is_empty());
    Ok(())
}

#[test]
fn each_progress_signal_herdr_sha_ci_and_review_resets_the_three_hour_timer()
-> Result<(), Box<dyn Error>> {
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let mut tracker = BlockedTracker::new(RunMode::Live, clock.now()?, BlockedConfig::default());

    let mut agent = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 1,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let mut pr = PrBuilder::open(100, 'a', "2026-12-16T08:00:00Z").build()?;

    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(150))?;
    agent = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 2,
        completion_seq: Some(2),
        focused: false,
        revision: 1,
    })?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(30))?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_hours(2))?;
    pr = PrBuilder::open(100, 'b', "2026-12-16T13:00:00Z").build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(30))?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_hours(2))?;
    pr = PrBuilder::open(100, 'b', "2026-12-16T15:30:00Z")
        .ci(ci_run("ci-1", "ci", 1, CiStatus::Queued, None, None)?)
        .build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(150))?;
    let failed_ci = ci_run(
        "ci-1",
        "ci",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        Some("2026-12-16T18:00:00Z"),
    )?;
    pr = PrBuilder::open(100, 'b', "2026-12-16T18:00:00Z")
        .ci(failed_ci.clone())
        .build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_mins(150))?;
    pr = PrBuilder::open(100, 'b', "2026-12-16T20:30:00Z")
        .ci(failed_ci)
        .review(review(
            "rev-1",
            "alice",
            ReviewDecision::ChangesRequested,
            Some("2026-12-16T20:25:00Z"),
        )?)
        .build()?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_secs(3 * 3600 - 1))?;
    observe_combined_none(&mut tracker, &clock, &pr, &agent)?;

    let _ = clock.advance(Duration::from_secs(1))?;
    let stalled = tracker.evaluate_with_clock(
        &clock,
        vec![WorkObservation::from_pull_request_and_agent(&pr, &agent)],
        |_| false,
        |_| None,
    )?;
    assert_eq!(stalled.new_decisions.len(), 1);
    let decision = stalled.new_decisions.first().ok_or("expected decision")?;
    assert_eq!(decision.kind().as_str(), KIND_DECLARED_BLOCKED);
    assert_eq!(decision.event_ids().len(), 2);
    Ok(())
}

#[test]
fn non_progress_changes_and_reordered_lists_do_not_reset_timer() -> Result<(), Box<dyn Error>> {
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let mut tracker = BlockedTracker::new(RunMode::DryRun, clock.now()?, BlockedConfig::default());

    let ci_a = ci_run(
        "ci-a",
        "lint",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Success),
        Some("2026-12-16T07:55:00Z"),
    )?;
    let ci_b = ci_run(
        "ci-b",
        "test",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        Some("2026-12-16T07:56:00Z"),
    )?;
    let rev_a = review(
        "rev-a",
        "alice",
        ReviewDecision::Commented,
        Some("2026-12-16T07:57:00Z"),
    )?;
    let rev_b = review(
        "rev-b",
        "bob",
        ReviewDecision::Approved,
        Some("2026-12-16T07:58:00Z"),
    )?;

    let agent_t0 = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 5,
        completion_seq: None,
        focused: false,
        revision: 10,
    })?;
    let pr_t0 = PrBuilder::open(7, 'a', "2026-12-16T08:00:00Z")
        .title("Original title")
        .ci(ci_a.clone())
        .ci(ci_b.clone())
        .review(rev_a.clone())
        .review(rev_b.clone())
        .build()?;

    observe_combined_none(&mut tracker, &clock, &pr_t0, &agent_t0)?;

    let _ = clock.advance(Duration::from_hours(2))?;
    let agent_t1 = make_agent(&AgentSpec {
        terminal_id: "term_1",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 5,
        completion_seq: None,
        focused: true,
        revision: 99,
    })?;
    let pr_t1 = PrBuilder::open(7, 'a', "2026-12-16T10:00:00Z")
        .title("Edited title only")
        .ci(ci_b)
        .ci(ci_a)
        .review(rev_b)
        .review(rev_a)
        .comment(Comment::new(
            ExternalId::parse("c-1")?,
            ActorId::parse("bob")?,
            ts("2026-12-16T09:50:00Z")?,
            ts("2026-12-16T09:50:00Z")?,
        )?)
        .task(PullRequestTask::new(
            ExternalId::parse("task-1")?,
            TaskState::Open,
            NonEmptyText::parse("Follow-up note")?,
            Some(ts("2026-12-16T09:55:00Z")?),
        ))
        .build()?;

    observe_combined_none(&mut tracker, &clock, &pr_t1, &agent_t1)?;

    let _ = clock.advance(Duration::from_hours(1))?;
    let eval_3h = tracker.evaluate_with_clock(
        &clock,
        vec![WorkObservation::from_pull_request_and_agent(
            &pr_t1, &agent_t1,
        )],
        |_| false,
        |_| None,
    )?;
    assert_eq!(eval_3h.new_decisions.len(), 1);
    Ok(())
}

#[test]
fn dry_run_simulated_blocked_decisions_become_obsolete_without_replay() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("simulated-blocked-obsolete")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let herdr = StubHerdr::new(herdr_snapshot(Vec::new())?);
    let codexbar = StubCodexbar::codex_eligible();
    let dispatcher = RecordingDispatcher::accepting();
    let pr_a = PrBuilder::open(55, 'a', "2026-12-16T08:00:00Z").build()?;
    let pr_b = PrBuilder::open(55, 'b', "2026-12-16T11:02:00Z").build()?;
    let pr_closed = PrBuilder::open(55, 'b', "2026-12-16T14:04:00Z")
        .state(PullRequestState::Merged)
        .build()?;
    let short = BlockedConfig::from_secs(3600)?;
    let normal = BlockedConfig::default();

    for (at, pr, config, expected) in [
        ("2026-12-16T08:00:00Z", pr_a.clone(), short, (0, 0)),
        ("2026-12-16T09:00:00Z", pr_a.clone(), short, (1, 0)),
        ("2026-12-16T09:30:00Z", pr_a.clone(), short, (0, 0)),
        ("2026-12-16T09:32:00Z", pr_a.clone(), normal, (0, 1)),
        ("2026-12-16T11:00:00Z", pr_a, normal, (1, 0)),
        ("2026-12-16T11:02:00Z", pr_b.clone(), normal, (0, 1)),
        ("2026-12-16T14:02:00Z", pr_b, normal, (1, 0)),
        ("2026-12-16T14:04:00Z", pr_closed, normal, (0, 1)),
    ] {
        let report = run_pass_with_blocked_config(
            &store,
            ts(at)?,
            &herdr,
            &StubAdapter::new(adapter_result(ts(at)?, vec![pr], Vec::new())?),
            &codexbar,
            &dispatcher,
            config,
        )?;
        assert_eq!(
            (report.counters.wakeups, report.counters.decisions_obsoleted),
            expected,
            "unexpected wakeups/obsoletions at {at}"
        );
        assert!(report.pending_decisions.is_empty());
    }
    let persisted = store.load_state()?.ok_or("expected state")?;
    assert!(persisted.decisions().is_empty());
    assert_eq!(persisted.history().len(), 3);
    assert!(
        persisted
            .history()
            .iter()
            .all(|decision| decision.status() == DecisionStatus::Obsolete)
    );
    assert!(dispatcher.batches().is_empty());
    Ok(())
}

#[test]
fn progress_after_blocked_obsoletes_pending_decision_and_allows_fresh_stall_episode()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("progress-then-restall")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T09:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let cfg = BlockedConfig::default();

    let pr_a = PrBuilder::open(55, 'a', "2026-12-16T09:00:00Z").build()?;
    let pr_b = PrBuilder::open(55, 'b', "2026-12-16T12:15:00Z").build()?;
    let pr_a_again = PrBuilder::open(55, 'a', "2026-12-16T12:20:00Z").build()?;

    let _ = run_pr_pass(
        &store,
        clock.now()?,
        &empty_herdr,
        vec![pr_a.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;

    let p1 = run_pr_pass(
        &store,
        clock.advance(Duration::from_hours(3))?,
        &empty_herdr,
        vec![pr_a.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 1);
    let d1 = p1.created_decisions.first().ok_or("expected D1")?.clone();

    let p2 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(10))?,
        &empty_herdr,
        vec![pr_a],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p2.counters.decisions_created, 0);
    assert_eq!(p2.counters.decisions_obsoleted, 0);
    assert_eq!(p2.pending_decisions, vec![d1.clone()]);

    let p3 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(5))?,
        &empty_herdr,
        vec![pr_b],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p3.counters.decisions_obsoleted, 1);
    assert_eq!(p3.obsoleted_decisions, vec![d1.clone()]);
    assert!(p3.pending_decisions.is_empty());

    let p4 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(5))?,
        &empty_herdr,
        vec![pr_a_again.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p4.counters.decisions_created, 0);

    let p5 = run_pr_pass(
        &store,
        clock.advance(Duration::from_hours(3))?,
        &empty_herdr,
        vec![pr_a_again],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p5.counters.decisions_created, 1);
    let d2 = p5.created_decisions.first().ok_or("expected D2")?.clone();
    assert_ne!(d1, d2);
    Ok(())
}

#[test]
fn closed_pr_and_done_or_unattached_herdr_agents_obsolete_pending_and_do_not_declare_blocked()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("inactive-work")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let cfg = BlockedConfig::default();

    let active_agent = make_agent(&AgentSpec {
        terminal_id: "term_active",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Blocked,
        state_change_seq: 10,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let done_agent = make_agent(&AgentSpec {
        terminal_id: "term_done",
        pane_id: "w1:p2",
        agent_name: Some("agy"),
        status: AgentStatus::Done,
        state_change_seq: 20,
        completion_seq: Some(20),
        focused: false,
        revision: 1,
    })?;
    let shell_pane = make_agent(&AgentSpec {
        terminal_id: "term_shell",
        pane_id: "w1:p3",
        agent_name: None,
        status: AgentStatus::Unknown,
        state_change_seq: 0,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let pr_open = PrBuilder::open(9, 'a', "2026-12-16T08:00:00Z").build()?;

    let snap_active = herdr_snapshot(vec![active_agent, done_agent.clone(), shell_pane.clone()])?;
    let baseline = run_pr_pass(
        &store,
        clock.now()?,
        &snap_active,
        vec![pr_open.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;

    assert_eq!(baseline.counters.decisions_created, 1);
    let p1 = run_pr_pass(
        &store,
        clock.advance(Duration::from_hours(3))?,
        &snap_active,
        vec![pr_open],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 1);

    let finished_agent = make_agent(&AgentSpec {
        terminal_id: "term_active",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Done,
        state_change_seq: 11,
        completion_seq: Some(11),
        focused: false,
        revision: 2,
    })?;
    let snap_done = herdr_snapshot(vec![finished_agent, done_agent, shell_pane])?;
    let pr_merged = PrBuilder::open(9, 'a', "2026-12-16T11:10:00Z")
        .state(PullRequestState::Merged)
        .build()?;
    let p2 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(10))?,
        &snap_done,
        vec![pr_merged],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p2.counters.decisions_obsoleted, 2);
    assert_eq!(p2.counters.decisions_created, 0);
    assert!(p2.pending_decisions.is_empty());
    Ok(())
}

#[test]
fn degraded_scope_defers_blocked_pr_without_obsoleting_or_false_declaration()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("degraded-blocked")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let cfg = BlockedConfig::default();

    let pr1 = PrBuilder::open(1, 'a', "2026-12-16T08:00:00Z").build()?;
    let pr2 = PrBuilder::open(2, 'b', "2026-12-16T08:00:00Z").build()?;
    let _ = run_pr_pass(
        &store,
        clock.now()?,
        &empty_herdr,
        vec![pr1.clone(), pr2.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;

    let partial_pr1 = PartialError::new(
        PartialErrorScope::PullRequest {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(1)?,
        },
        Some(ErrorCode::parse("graphql_partial")?),
        NonEmptyText::parse("Transient error on PR #1")?,
    );

    let p1 = run_pr_pass(
        &store,
        clock.advance(Duration::from_hours(3))?,
        &empty_herdr,
        vec![pr2.clone()],
        vec![partial_pr1.clone()],
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 1);
    assert_eq!(p1.counters.decisions_needed, 1);

    let p2 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(2))?,
        &empty_herdr,
        vec![pr1, pr2.clone()],
        Vec::new(),
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p2.counters.decisions_created, 1);
    assert_eq!(p2.counters.decisions_needed, 2);

    let p3 = run_pr_pass(
        &store,
        clock.advance(Duration::from_mins(2))?,
        &empty_herdr,
        vec![pr2],
        vec![partial_pr1],
        cfg,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p3.counters.decisions_obsoleted, 0);
    assert_eq!(p3.counters.decisions_deferred, 1);
    assert_eq!(p3.counters.decisions_needed, 1);
    Ok(())
}

#[test]
fn dry_run_isolation_threshold_raise_and_crash_recovery_preserve_invariants()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("resilience")?;
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let pr = PrBuilder::open(12, 'a', "2026-12-16T08:00:00Z").build()?;

    let cfg_1h = BlockedConfig::from_secs(3600)?;
    let cfg_3h = BlockedConfig::default();

    let _ = run_pr_pass(
        &dry_store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        cfg_1h,
        &DisabledWakeupDispatcher,
    )?;
    let dry_blocked_file = dry_store.paths().state_dir().join(BLOCKED_STATE_FILE_NAME);
    let live_blocked_file = live_store.paths().state_dir().join(BLOCKED_STATE_FILE_NAME);
    assert!(dry_blocked_file.exists());
    assert!(!live_blocked_file.exists());
    let blocked_before_1h = fs::read(&dry_blocked_file)?;

    let p1 = run_pr_pass(
        &dry_store,
        clock.advance(Duration::from_hours(1))?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        cfg_1h,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p1.counters.decisions_created, 1);
    let d1 = p1.created_decisions.first().ok_or("expected D1")?.clone();

    fs::write(&dry_blocked_file, &blocked_before_1h)?;
    let p_recover = run_pr_pass(
        &dry_store,
        clock.advance(Duration::from_mins(1))?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        cfg_1h,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_recover.counters.decisions_created, 0);
    assert_eq!(p_recover.pending_decisions, vec![d1.clone()]);

    let p_raised = run_pr_pass(
        &dry_store,
        clock.advance(Duration::from_mins(1))?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        cfg_3h,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_raised.counters.decisions_obsoleted, 1);
    assert!(p_raised.pending_decisions.is_empty());

    let p_3h = run_pr_pass(
        &dry_store,
        clock.advance(Duration::from_mins(118))?,
        &empty_herdr,
        vec![pr],
        Vec::new(),
        cfg_3h,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(p_3h.counters.decisions_created, 1);
    let d2 = p_3h.created_decisions.first().ok_or("expected D2")?.clone();
    assert_ne!(d1, d2);
    Ok(())
}

#[test]
fn corrupt_state_and_mode_mismatch_fail_closed_without_mutating_state() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("fail-closed")?;
    let dry_store = StateStore::new(tmp.path(), RunMode::DryRun);
    let live_store = StateStore::new(tmp.path(), RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let empty_herdr = herdr_snapshot(Vec::new())?;
    let pr = PrBuilder::open(12, 'a', "2026-12-16T08:00:00Z").build()?;

    let _ = run_pr_pass(
        &dry_store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        BlockedConfig::default(),
        &DisabledWakeupDispatcher,
    )?;
    let _ = run_pr_pass(
        &live_store,
        clock.now()?,
        &empty_herdr,
        vec![pr.clone()],
        Vec::new(),
        BlockedConfig::default(),
        &DisabledWakeupDispatcher,
    )?;

    let live_state_bytes = fs::read(live_store.paths().state_file())?;
    let dry_blocked_file = dry_store.paths().state_dir().join(BLOCKED_STATE_FILE_NAME);
    let live_blocked_file = live_store.paths().state_dir().join(BLOCKED_STATE_FILE_NAME);
    fs::copy(&dry_blocked_file, &live_blocked_file)?;

    let t_next = clock.advance(Duration::from_mins(1))?;
    assert!(matches!(
        run_pass(
            &live_store,
            t_next.clone(),
            &StubHerdr::new(empty_herdr.clone()),
            &StubAdapter::new(adapter_result(
                t_next.clone(),
                vec![pr.clone()],
                Vec::new()
            )?),
            &StubCodexbar::codex_eligible(),
            &DisabledWakeupDispatcher,
        ),
        Err(RunError::Store(_))
    ));
    assert_eq!(fs::read(live_store.paths().state_file())?, live_state_bytes);

    fs::write(&live_blocked_file, b"{corrupt")?;
    assert!(matches!(
        run_pass(
            &live_store,
            t_next.clone(),
            &StubHerdr::new(empty_herdr),
            &StubAdapter::new(adapter_result(t_next, vec![pr], Vec::new())?),
            &StubCodexbar::codex_eligible(),
            &DisabledWakeupDispatcher,
        ),
        Err(RunError::Store(_))
    ));
    assert_eq!(fs::read(live_store.paths().state_file())?, live_state_bytes);
    Ok(())
}

#[test]
fn clock_regression_duplicate_keys_and_malformed_blocked_schema_fail_closed()
-> Result<(), Box<dyn Error>> {
    let pr = PrBuilder::open(12, 'a', "2026-12-16T08:00:00Z").build()?;
    let mut tracker = BlockedTracker::new(
        RunMode::Live,
        ts("2026-12-16T10:00:00Z")?,
        BlockedConfig::default(),
    );
    assert!(matches!(
        tracker.evaluate_at(
            ts("2026-12-16T09:59:59Z")?,
            vec![WorkObservation::from_pull_request(&pr)],
            |_| false,
            |_| None,
        ),
        Err(RunError::ClockRegression { .. })
    ));
    assert!(matches!(
        tracker.evaluate_at(
            ts("2026-12-16T10:00:00Z")?,
            vec![
                WorkObservation::from_pull_request(&pr),
                WorkObservation::from_pull_request(&pr),
            ],
            |_| false,
            |_| None,
        ),
        Err(RunError::InvalidConfig { .. })
    ));

    let bad_schema = json!({
        "schema_version": 99,
        "mode": "live",
        "updated_at": "2026-12-16T10:00:00Z",
        "works": {}
    });
    assert!(serde_json::from_value::<BlockedTrackerState>(bad_schema).is_err());

    let bad_work = json!({
        "schema_version": 1,
        "mode": "live",
        "updated_at": "2026-12-16T10:00:00Z",
        "works": {
            "herdr:term_1": {
                "progress": { "herdr": null, "pr": null },
                "last_progress_at": "2026-12-16T10:00:00Z",
                "declared_decision_id": null
            }
        }
    });
    assert!(serde_json::from_value::<BlockedTrackerState>(bad_work).is_err());

    for invalid_key in ["", "unknown:foo", "pr:github:bad", "herdr:has space"] {
        assert!(invalid_key.parse::<WorkKey>().is_err());
    }
    Ok(())
}

#[test]
fn cli_exposes_and_validates_blocked_after_secs() -> Result<(), Box<dyn Error>> {
    let help = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["run", "--help"])
        .output()?;
    assert!(help.status.success());
    let help_text = String::from_utf8(help.stdout)?;
    assert!(help_text.contains("--blocked-after-secs"));

    let zero = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--blocked-after-secs",
            "0",
        ])
        .output()?;
    assert_eq!(zero.status.code(), Some(1));
    assert!(zero.stdout.is_empty());
    assert!(!zero.stderr.is_empty());
    Ok(())
}

#[test]
fn reported_blocked_creates_one_decision_immediately_and_resets_on_progress()
-> Result<(), Box<dyn Error>> {
    let mut state = BlockedTrackerState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    let mut spec = AgentSpec {
        terminal_id: "work-bot",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 1,
        completion_seq: None,
        focused: false,
        revision: 1,
    };
    state.seed_baseline(
        ts("2026-12-15T14:00:00Z")?,
        vec![WorkObservation::from_herdr_agent(&make_agent(&spec)?)],
    )?;
    spec.status = AgentStatus::Blocked;
    spec.state_change_seq = 2;
    let observe = |state: &mut BlockedTrackerState, minute: u8, spec: &AgentSpec<'_>| {
        state
            .evaluate_observations(
                ts(&format!("2026-12-15T14:{minute:02}:00Z"))?,
                BlockedConfig::default(),
                vec![WorkObservation::from_herdr_agent(&make_agent(spec)?)],
                |_| false,
                |_| None,
            )
            .map_err(Into::<Box<dyn Error>>::into)
    };
    assert_eq!(observe(&mut state, 1, &spec)?.new_decisions.len(), 1);
    assert!(observe(&mut state, 2, &spec)?.new_decisions.is_empty());
    spec.status = AgentStatus::Working;
    spec.state_change_seq = 3;
    assert_eq!(observe(&mut state, 3, &spec)?.obsolete_decisions.len(), 1);
    spec.status = AgentStatus::Blocked;
    spec.state_change_seq = 4;
    assert_eq!(observe(&mut state, 4, &spec)?.new_decisions.len(), 1);
    Ok(())
}

#[test]
fn reported_blocked_wakes_without_quota_and_respects_the_usual_debounce()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("reported-blocked-debounce")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let dispatcher = RecordingDispatcher::accepting();
    let mut spec = AgentSpec {
        terminal_id: "work-bot",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Working,
        state_change_seq: 1,
        completion_seq: None,
        focused: false,
        revision: 1,
    };
    let pass = |minute: u8, spec: &AgentSpec<'_>| -> Result<RunReport, Box<dyn Error>> {
        let at = ts(&format!("2026-12-15T14:{minute:02}:00Z"))?;
        Ok(run_pass(
            &store,
            at.clone(),
            &StubHerdr::new(herdr_snapshot(vec![make_agent(spec)?])?),
            &StubAdapter::new(adapter_result(at, vec![], vec![])?),
            &StubCodexbar {
                usage: HashMap::new(),
                guard: HashMap::new(),
            },
            &dispatcher,
        )?)
    };
    pass(0, &spec)?;
    spec.status = AgentStatus::Blocked;
    spec.state_change_seq = 2;
    let immediate = pass(1, &spec)?;
    assert_eq!(immediate.counters.decisions_created, 1);
    assert_eq!(immediate.counters.wakeups, 1);
    spec.state_change_seq = 3;
    assert_eq!(pass(2, &spec)?.counters.wakeups, 0);
    assert_eq!(pass(11, &spec)?.counters.wakeups, 1);
    assert_eq!(dispatcher.batches().len(), 2);
    let persisted = store.load_state()?.ok_or("state")?;
    assert_eq!(persisted.planning().incidents.incidents.len(), 1);
    let incident = persisted
        .planning()
        .incidents
        .incidents
        .values()
        .next()
        .ok_or("incident")?;
    assert_eq!(incident.task, "herdr:work-bot");
    assert_eq!(incident.blocked_seconds, 600);
    assert_eq!(
        incident.publication,
        agent_supervisor::incidents::Publication::Arbitration
    );
    Ok(())
}

#[test]
fn a_reported_blocked_agent_is_queued_on_the_initial_baseline() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("initial-blocked")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let at = ts("2026-12-15T14:00:00Z")?;
    let agent = make_agent(&AgentSpec {
        terminal_id: "work-bot",
        pane_id: "w1:p1",
        agent_name: Some("codex"),
        status: AgentStatus::Blocked,
        state_change_seq: 2,
        completion_seq: None,
        focused: false,
        revision: 1,
    })?;
    let baseline = run_pass(
        &store,
        at.clone(),
        &StubHerdr::new(herdr_snapshot(vec![agent])?),
        &StubAdapter::new(adapter_result(at, vec![], vec![])?),
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert_eq!(baseline.counters.decisions_created, 1);
    assert_eq!(baseline.pending_decisions.len(), 1);
    assert!(
        store
            .load_state()?
            .ok_or("state")?
            .decisions()
            .iter()
            .all(|decision| decision.kind().as_str() == KIND_DECLARED_BLOCKED)
    );
    Ok(())
}
