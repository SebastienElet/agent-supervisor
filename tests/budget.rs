#[path = "support/planning.rs"]
#[expect(
    dead_code,
    reason = "integration suites use different scheduling entry points"
)]
mod scheduling;
use scheduling::run_pass_with_budget;
use std::{
    collections::HashMap,
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, Comment, CommitSha,
    ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest, PullRequestInput,
    PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_planning::budget::{
    BudgetBlockReason, BudgetError, BudgetGate, BudgetPolicy, GrokBotUsageProbe,
    GrokBotUsageReading, PLAN_WAKEUP_COST_HIGH_PERCENT, PLAN_WAKEUP_COST_LOW_PERCENT,
    PLAN_WAKEUP_COST_NOMINAL_PERCENT, Percent, WEEKLY_BUDGET_LIMIT_PERCENT, WakeupCostAssumption,
    evaluate_budget_gate,
};
use agent_supervisor_planning::wakeup::{UtcOffset, WakeupPolicy, WindowTimezone};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError, SystemCodexbarRunner,
};
use agent_supervisor_process::usage::{
    GROK_BOT_WINDOW_ID, parse_grok_bot_usage, read_grok_bot_usage,
};
use agent_supervisor_runtime::budget::evaluate_state_budget_gate;
use agent_supervisor_runtime::run::{
    AdapterSource, HerdrSource, KIND_DECLARED_BLOCKED, KIND_PR_COMMENT, RunError, RunPolicies,
    RunReport, WakeupBatch, WakeupDispatcher, WakeupOutcome, extract_wakeup_timestamps,
};
use agent_supervisor_store::claims::{Clock, ManualClock};
use agent_supervisor_store::store::{
    DecisionId, HandledRecord, RunLockAcquisition, RunMode, StateStore,
};
use serde_json::{Value, json};

const HERDR_EMPTY_FIXTURE: &str = include_str!("fixtures/herdr/snapshot_no_agents.json");
const CODEX_USAGE_OK: &str = include_str!("fixtures/codexbar/codex_usage_ok.json");
const CODEX_GUARD_OK: &str = include_str!("fixtures/codexbar/codex_guard_ok.json");
const CURSOR_USAGE_OK: &str = include_str!("fixtures/codexbar/cursor_usage_ok.json");

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-budget-{prefix}-{}-{seq}",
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
    fn codex_eligible_with_cursor_usage(cursor_usage: Result<CommandOutput, RunnerError>) -> Self {
        let mut usage = HashMap::new();
        usage.insert(
            Provider::Codex,
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: CODEX_USAGE_OK.to_owned(),
                stderr: String::new(),
            }),
        );
        usage.insert(Provider::Cursor, cursor_usage);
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

    fn with_cursor_only(cursor_usage: Result<CommandOutput, RunnerError>) -> Self {
        let mut usage = HashMap::new();
        usage.insert(Provider::Cursor, cursor_usage);
        Self {
            usage,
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

fn ok_output(stdout: impl Into<String>) -> CommandOutput {
    CommandOutput {
        exit_code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

mod support;

use support::write_executable;

fn assert_approx(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

fn cursor_fixture_with_grok_bot(used_percent: &Value) -> Result<String, Box<dyn Error>> {
    let mut parsed: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    let extras = parsed
        .as_array_mut()
        .and_then(|arr| arr.first_mut())
        .and_then(|entry| entry.get_mut("usage"))
        .and_then(|usage| usage.get_mut("extraRateWindows"))
        .and_then(Value::as_array_mut)
        .ok_or("cursor fixture missing extraRateWindows")?;
    for item in extras {
        if item.get("id").and_then(Value::as_str) == Some(GROK_BOT_WINDOW_ID) {
            let window = item
                .get_mut("window")
                .and_then(Value::as_object_mut)
                .ok_or("cursor-grok-bot missing window object")?;
            window.insert("usedPercent".to_owned(), used_percent.clone());
        }
    }
    Ok(serde_json::to_string(&parsed)?)
}

fn available_probe(used_percent: f64) -> GrokBotUsageProbe {
    GrokBotUsageProbe::Available(GrokBotUsageReading {
        used_percent,
        window_minutes: Some(10_080),
        resets_at: Some("2026-12-21T07:07:03Z".to_owned()),
    })
}

fn comment(id: &str, author: &str, at: &Timestamp) -> Result<Comment, Box<dyn Error>> {
    Ok(Comment::new(
        ExternalId::parse(id)?,
        ActorId::parse(author)?,
        at.clone(),
        at.clone(),
    )?)
}

fn pr_snapshot(at: &Timestamp, comments: Vec<Comment>) -> Result<AdapterResult, Box<dyn Error>> {
    let pr = PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme-corp/service")?,
        number: PullRequestNumber::new(42)?,
        title: NonEmptyText::parse("PR #42")?,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse(std::iter::repeat_n('a', 40).collect::<String>())?,
        author: ActorId::parse("alice")?,
        updated_at: at.clone(),
        ci_runs: Vec::new(),
        reviews: Vec::new(),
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

struct BudgetRunHarness {
    _tmp: TempDir,
    store: StateStore,
    herdr: StaticHerdr,
    clock: ManualClock,
    policies: RunPolicies,
    low_usage_codexbar: StubCodexbar,
    dispatcher: RecordingDispatcher,
    comments: Vec<Comment>,
}

impl BudgetRunHarness {
    fn new(label: &str, start_at: &str, mode: RunMode) -> Result<Self, Box<dyn Error>> {
        let tmp = TempDir::new(label)?;
        let store = StateStore::new(tmp.path(), mode);
        let policies = RunPolicies {
            wakeup: WakeupPolicy::default(),
            budget: BudgetPolicy::default()
                .with_weekly_morning_reports_cost_percent(1.86)?
                .with_average_wakeup_cost_percent(0.06)?
                .with_max_grok_bot_usage_percent(85.0)?,
            ..RunPolicies::default()
        };
        let low_usage_codexbar = StubCodexbar::codex_eligible_with_cursor_usage(Ok(ok_output(
            cursor_fixture_with_grok_bot(&json!(42.0))?,
        )));
        Ok(Self {
            _tmp: tmp,
            store,
            herdr: StaticHerdr::ok()?,
            clock: ManualClock::new(ts(start_at)?),
            policies,
            low_usage_codexbar,
            dispatcher: RecordingDispatcher::accepting(),
            comments: Vec::new(),
        })
    }

    fn poll_with(
        &self,
        codexbar: &dyn CodexbarRunner,
        dispatcher: &dyn WakeupDispatcher,
    ) -> Result<RunReport, RunError> {
        let Ok(now) = self.clock.now() else {
            return Err(RunError::InvalidConfig {
                reason: "manual clock failed",
            });
        };
        let Ok(snap) = pr_snapshot(&now, self.comments.clone()) else {
            return Err(RunError::InvalidConfig {
                reason: "snapshot construction failed",
            });
        };
        run_pass_with_budget(
            &self.store,
            now,
            &self.herdr,
            &StubAdapter::ok(snap),
            codexbar,
            dispatcher,
            &self.policies,
        )
    }

    fn poll_low(&self) -> Result<RunReport, RunError> {
        self.poll_with(&self.low_usage_codexbar, &self.dispatcher)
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

fn setup_fake_cli_env(root: &Path) -> Result<(PathBuf, String), Box<dyn Error>> {
    let bin_dir = root.join("bin");
    let state_dir = root.join("state");
    fs::create_dir_all(&bin_dir)?;

    let herdr_file = root.join("herdr.json");
    let gh_file = root.join("gh.json");
    let codex_usage_file = root.join("codex_usage.json");
    let codex_guard_file = root.join("codex_guard.json");
    fs::write(&herdr_file, HERDR_EMPTY_FIXTURE)?;
    fs::write(
        &gh_file,
        include_str!("fixtures/github_graphql_complete.json"),
    )?;
    fs::write(&codex_usage_file, CODEX_USAGE_OK)?;
    fs::write(&codex_guard_file, CODEX_GUARD_OK)?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!("#!/bin/sh\ncat '{}'\n", herdr_file.display()),
    )?;
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\ncat > /dev/null\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\n",
            gh_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("codexbar"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ]; then cat '{}'; exit 0; fi\nif [ \"$1\" = \"guard\" ]; then cat '{}'; exit 0; fi\nexit 1\n",
            codex_usage_file.display(),
            codex_guard_file.display()
        ),
    )?;
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        env::var("PATH").unwrap_or_default()
    );
    Ok((state_dir, path_env))
}

#[path = "budget/limits.rs"]
mod limits;

#[path = "budget/dispatch.rs"]
mod dispatch;

#[path = "budget/toml_cli.rs"]
mod toml_cli;
