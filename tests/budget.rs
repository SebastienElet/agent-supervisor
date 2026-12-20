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

use agent_supervisor::{
    budget::{
        BudgetBlockReason, BudgetError, BudgetGate, BudgetPolicy, GROK_BOT_WINDOW_ID,
        GrokBotUsageProbe, GrokBotUsageReading, MAX_GROK_BOT_USAGE_PERCENT_EXCLUSIVE,
        PLAN_WAKEUP_COST_HIGH_PERCENT, PLAN_WAKEUP_COST_LOW_PERCENT,
        PLAN_WAKEUP_COST_NOMINAL_PERCENT, Percent, WEEKLY_BUDGET_LIMIT_PERCENT,
        WakeupCostAssumption, evaluate_budget_gate, evaluate_state_budget_gate,
        parse_grok_bot_usage, read_grok_bot_usage,
    },
    claims::{Clock, ManualClock},
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{
        CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError, SystemCodexbarRunner,
    },
    run::{
        AdapterSource, HerdrSource, KIND_DECLARED_BLOCKED, KIND_PR_COMMENT, RunError, RunPolicies,
        RunReport, UtcOffset, WakeupBatch, WakeupDispatcher, WakeupOutcome, WakeupPolicy,
        WindowTimezone, extract_wakeup_timestamps,
    },
    state::{
        ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, Comment, CommitSha,
        ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest, PullRequestInput,
        PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
    },
    store::{DecisionId, HandledRecord, RunLockAcquisition, RunMode, StateStore},
};
use serde_json::{Value, json};

const HERDR_MIXED_FIXTURE: &str = include_str!("fixtures/herdr/snapshot_mixed_statuses.json");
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
            snapshot: parse_snapshot_str(HERDR_MIXED_FIXTURE)?,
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
                .with_average_wakeup_cost_percent(0.06)?,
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
    fs::write(&herdr_file, HERDR_MIXED_FIXTURE)?;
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

#[test]
fn weekly_cap_formula_stays_strictly_under_two_percent_across_plan_assumptions_and_measured_costs()
-> Result<(), Box<dyn Error>> {
    assert_approx(
        WakeupCostAssumption::Low.as_f64(),
        PLAN_WAKEUP_COST_LOW_PERCENT,
    );
    assert_approx(
        WakeupCostAssumption::Nominal.as_f64(),
        PLAN_WAKEUP_COST_NOMINAL_PERCENT,
    );
    assert_approx(
        WakeupCostAssumption::High.as_f64(),
        PLAN_WAKEUP_COST_HIGH_PERCENT,
    );

    let exact_cases = [
        (0.20, 0.04, 44_usize, 9_usize),
        (0.20, 0.06, 29_usize, 6_usize),
        (0.20, 0.09, 19_usize, 4_usize),
        (0.00, 0.04, 49_usize, 10_usize),
        (0.45, 0.04, 38_usize, 8_usize),
        (0.45, 0.06, 25_usize, 5_usize),
        (0.45, 0.09, 17_usize, 4_usize),
        (0.45, 0.073, 21_usize, 5_usize),
        (1.85, 0.04, 3_usize, 1_usize),
        (1.97, 0.04, 0_usize, 0_usize),
        (2.00, 0.04, 0_usize, 0_usize),
        (2.50, 0.04, 0_usize, 0_usize),
    ];

    for (reports_cost, wakeup_cost, expected_weekly, expected_daily) in exact_cases {
        let policy = BudgetPolicy::default()
            .with_weekly_morning_reports_cost_percent(reports_cost)?
            .with_average_wakeup_cost_percent(wakeup_cost)?;
        let caps = policy.compute_caps();
        assert_eq!(
            caps.weekly_cap, expected_weekly,
            "reports={reports_cost} wakeup={wakeup_cost}"
        );
        assert_eq!(
            caps.daily_cap, expected_daily,
            "reports={reports_cost} wakeup={wakeup_cost}"
        );
        if reports_cost < WEEKLY_BUDGET_LIMIT_PERCENT {
            assert!(
                caps.projected_weekly_max_percent < WEEKLY_BUDGET_LIMIT_PERCENT,
                "projected {} must stay strictly below 2% (reports={reports_cost}, wakeup={wakeup_cost})",
                caps.projected_weekly_max_percent
            );
            let with_one_more =
                caps.projected_weekly_max_percent + caps.average_wakeup_cost_percent;
            assert!(
                with_one_more >= WEEKLY_BUDGET_LIMIT_PERCENT - 1e-9,
                "weekly_cap={} is not tight: one more gives {with_one_more}",
                caps.weekly_cap
            );
        }
    }

    let daily_helper = BudgetPolicy::from_assumption(WakeupCostAssumption::Nominal)
        .with_daily_morning_report_cost_percent(0.04)?;
    assert_eq!(daily_helper.compute_caps().weekly_cap, 29);
    assert_eq!(daily_helper.compute_caps().daily_cap, 6);

    let four_day_week = BudgetPolicy::default()
        .with_working_days_per_week(4)?
        .with_daily_morning_report_cost_percent(0.05)?
        .with_wakeup_cost_assumption(WakeupCostAssumption::High);
    assert_eq!(four_day_week.compute_caps().weekly_cap, 19);
    assert_eq!(four_day_week.compute_caps().daily_cap, 5);

    for invalid_wakeup in [0.0, -0.01, f64::NAN, f64::INFINITY, 100.01, 0.000_000_1] {
        assert!(matches!(
            BudgetPolicy::default().with_average_wakeup_cost_percent(invalid_wakeup),
            Err(BudgetError::InvalidConfig { .. })
        ));
    }
    for invalid_reports in [-0.01, f64::NAN, f64::NEG_INFINITY, 100.01] {
        assert!(matches!(
            BudgetPolicy::default().with_weekly_morning_reports_cost_percent(invalid_reports),
            Err(BudgetError::InvalidConfig { .. })
        ));
    }
    for invalid_days in [0_usize, 6_usize] {
        assert!(matches!(
            BudgetPolicy::default().with_working_days_per_week(invalid_days),
            Err(BudgetError::InvalidConfig { .. })
        ));
    }
    for invalid_grok_limit in [0.0, -1.0, 85.01, 90.0, f64::NAN, f64::INFINITY] {
        assert!(matches!(
            BudgetPolicy::default().with_max_grok_bot_usage_percent(invalid_grok_limit),
            Err(BudgetError::InvalidConfig { .. })
        ));
    }
    assert!(Percent::from_micro_percent(100_000_001).is_err());
    Ok(())
}

#[test]
fn daily_and_weekly_counts_are_reporting_only_with_calendar_resets() -> Result<(), Box<dyn Error>> {
    let policy = BudgetPolicy::default();
    let probe_ok = available_probe(40.0);

    let monday_four = vec![
        ts("2026-12-14T08:00:00Z")?,
        ts("2026-12-14T09:00:00Z")?,
        ts("2026-12-14T10:00:00Z")?,
        ts("2026-12-14T11:00:00Z")?,
    ];
    let allowed_mon = evaluate_budget_gate(
        &ts("2026-12-14T12:00:00Z")?,
        &monday_four,
        &probe_ok,
        &policy,
    )?;
    let BudgetGate::Allow { counters, .. } = allowed_mon else {
        return Err(format!("expected allowance at former daily cap, got {allowed_mon:?}").into());
    };
    assert_eq!(counters.wakeups_today, 4);
    assert_eq!(counters.daily_cap, 4);
    assert_eq!(counters.wakeups_this_week, 4);
    assert_eq!(counters.weekly_cap, 17);
    assert_eq!(counters.remaining_today, 0);
    assert_eq!(counters.remaining_this_week, 13);

    let tuesday_reset = ts("2026-12-15T00:00:00Z")?;
    let allowed_tue = evaluate_budget_gate(&tuesday_reset, &monday_four, &probe_ok, &policy)?;
    assert!(matches!(
        allowed_tue,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_today == 0
                && counters.wakeups_this_week == 4
                && counters.remaining_today == 4
    ));

    let mut sixteen_mon_thu = Vec::new();
    for day in [14_u8, 15, 16, 17] {
        for hour in [8_u8, 10, 12, 14] {
            sixteen_mon_thu.push(ts(&format!("2026-12-{day:02}T{hour:02}:00:00Z"))?);
        }
    }
    let fri_first = evaluate_budget_gate(
        &ts("2026-12-18T08:00:00Z")?,
        &sixteen_mon_thu,
        &probe_ok,
        &policy,
    )?;
    assert!(matches!(
        fri_first,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_this_week == 16
                && counters.remaining_this_week == 1
                && counters.remaining_today == 1
    ));

    let mut seventeen = sixteen_mon_thu;
    seventeen.push(ts("2026-12-18T08:00:00Z")?);
    let fri_second =
        evaluate_budget_gate(&ts("2026-12-18T09:00:00Z")?, &seventeen, &probe_ok, &policy)?;
    let BudgetGate::Allow { counters, .. } = fri_second else {
        return Err(format!("expected allowance at former weekly cap, got {fri_second:?}").into());
    };
    assert_eq!(counters.wakeups_this_week, 17);
    assert_eq!(counters.remaining_this_week, 0);
    assert_eq!(counters.remaining_today, 0);

    seventeen.push(ts("2026-12-18T09:00:00Z")?);
    assert!(matches!(
        evaluate_budget_gate(&ts("2026-12-18T10:00:00Z")?, &seventeen, &probe_ok, &policy)?,
        BudgetGate::Allow { counters, .. } if counters.wakeups_this_week == 18
    ));

    let next_monday = ts("2026-12-21T00:00:00Z")?;
    let allowed_next_week = evaluate_budget_gate(&next_monday, &seventeen, &probe_ok, &policy)?;
    assert!(matches!(
        allowed_next_week,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_this_week == 0 && counters.wakeups_today == 0
    ));

    for weekend in ["2026-12-19T12:00:00Z", "2026-12-20T12:00:00Z"] {
        let gate = evaluate_budget_gate(&ts(weekend)?, &[], &probe_ok, &policy)?;
        let BudgetGate::Block(def) = gate else {
            return Err(format!("expected weekend block at {weekend}").into());
        };
        assert_eq!(def.reason, BudgetBlockReason::NonWorkingDay);
        assert_eq!(def.next_budget_reset_at, Some(ts("2026-12-21T00:00:00Z")?));
    }

    let zero_policy = BudgetPolicy::default().with_weekly_morning_reports_cost_percent(2.0)?;
    let zero_gate =
        evaluate_budget_gate(&ts("2026-12-14T10:00:00Z")?, &[], &probe_ok, &zero_policy)?;
    assert!(matches!(zero_gate, BudgetGate::Allow { .. }));
    let weekend = evaluate_budget_gate(&ts("2026-12-19T12:00:00Z")?, &[], &probe_ok, &zero_policy)?;
    assert!(matches!(weekend, BudgetGate::Block(def)
        if def.reason == BudgetBlockReason::NonWorkingDay
            && def.next_budget_reset_at == Some(ts("2026-12-21T00:00:00Z")?)
    ));
    Ok(())
}

#[test]
fn timezone_dst_deduplication_and_clock_regression_are_enforced() -> Result<(), Box<dyn Error>> {
    let paris = BudgetPolicy::default()
        .with_weekly_morning_reports_cost_percent(1.85)?
        .with_average_wakeup_cost_percent(0.04)?
        .with_timezone(WindowTimezone::EuropeParis);
    let probe_ok = available_probe(25.0);

    let monday_late = vec![ts("2026-12-14T22:30:00Z")?, ts("2026-12-14T22:30:00.000Z")?];
    let still_monday = evaluate_budget_gate(
        &ts("2026-12-14T22:59:59Z")?,
        &monday_late,
        &probe_ok,
        &paris,
    )?;
    let BudgetGate::Allow { counters, .. } = still_monday else {
        return Err(format!("expected Monday allowance in CET, got {still_monday:?}").into());
    };
    assert_eq!(counters.wakeups_today, 1);

    let tuesday_cet = evaluate_budget_gate(
        &ts("2026-12-14T23:00:00Z")?,
        &monday_late,
        &probe_ok,
        &paris,
    )?;
    assert!(matches!(
        tuesday_cet,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_today == 0 && counters.wakeups_this_week == 1
    ));

    let fri_before_spring_dst = vec![ts("2026-03-27T10:00:00Z")?];
    let blocked_spring = evaluate_budget_gate(
        &ts("2026-03-28T11:00:00Z")?,
        &fri_before_spring_dst,
        &probe_ok,
        &paris,
    )?;
    let BudgetGate::Block(def_spring) = blocked_spring else {
        return Err(format!("expected weekend block before DST, got {blocked_spring:?}").into());
    };
    assert_eq!(
        def_spring.next_budget_reset_at,
        Some(ts("2026-03-29T22:00:00Z")?)
    );
    let spring_monday_gate = evaluate_budget_gate(
        &ts("2026-03-29T22:00:00Z")?,
        &fri_before_spring_dst,
        &probe_ok,
        &paris,
    )?;
    assert!(matches!(
        spring_monday_gate,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_this_week == 0 && counters.wakeups_today == 0
    ));

    let fri_before_autumn_dst = vec![ts("2026-10-23T10:00:00Z")?];
    let blocked_autumn = evaluate_budget_gate(
        &ts("2026-10-24T11:00:00Z")?,
        &fri_before_autumn_dst,
        &probe_ok,
        &paris,
    )?;
    let BudgetGate::Block(def_autumn) = blocked_autumn else {
        return Err(
            format!("expected weekend block before autumn DST, got {blocked_autumn:?}").into(),
        );
    };
    assert_eq!(
        def_autumn.next_budget_reset_at,
        Some(ts("2026-10-25T23:00:00Z")?)
    );
    let autumn_monday_gate = evaluate_budget_gate(
        &ts("2026-10-25T23:00:00Z")?,
        &fri_before_autumn_dst,
        &probe_ok,
        &paris,
    )?;
    assert!(matches!(
        autumn_monday_gate,
        BudgetGate::Allow { counters, .. }
            if counters.wakeups_this_week == 0 && counters.wakeups_today == 0
    ));

    let fixed = BudgetPolicy::default()
        .with_timezone(WindowTimezone::Fixed(UtcOffset::from_minutes(-300)?));
    let reg = evaluate_budget_gate(
        &ts("2026-12-15T10:00:00Z")?,
        &[ts("2026-12-15T10:00:01Z")?],
        &probe_ok,
        &fixed,
    );
    assert!(matches!(reg, Err(BudgetError::ClockRegression { .. })));
    Ok(())
}

#[test]
fn grok_bot_85_percent_threshold_blocks_at_and_above_85_and_allows_strictly_below()
-> Result<(), Box<dyn Error>> {
    let policy = BudgetPolicy::default();
    let now = ts("2026-12-15T10:00:00Z")?;

    let fixture_runner = StubCodexbar::with_cursor_only(Ok(ok_output(CURSOR_USAGE_OK)));
    let fixture_probe = read_grok_bot_usage(&fixture_runner);
    let GrokBotUsageProbe::Available(reading) = &fixture_probe else {
        return Err(format!("expected Available from real fixture, got {fixture_probe:?}").into());
    };
    assert!((reading.used_percent - 85.094_314).abs() < 1e-6);
    assert_eq!(reading.window_minutes, Some(10_080));

    let fixture_gate = evaluate_budget_gate(&now, &[], &fixture_probe, &policy)?;
    let BudgetGate::Block(def) = fixture_gate else {
        return Err(format!("expected block on 85.094314%, got {fixture_gate:?}").into());
    };
    assert_eq!(def.reason, BudgetBlockReason::GrokBotUsageExceeded);
    assert_eq!(def.grok_bot_used_percent, Some(reading.used_percent));
    assert_approx(
        def.grok_bot_limit_percent,
        MAX_GROK_BOT_USAGE_PERCENT_EXCLUSIVE,
    );
    assert_eq!(def.next_budget_reset_at, None);

    for allowed_pct in [0.0, 42.5, 84.99, 84.999_999] {
        let payload = cursor_fixture_with_grok_bot(&json!(allowed_pct))?;
        let runner = StubCodexbar::with_cursor_only(Ok(ok_output(payload)));
        let probe = read_grok_bot_usage(&runner);
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(
            matches!(gate, BudgetGate::Allow { grok_bot_used_percent, .. } if (grok_bot_used_percent - allowed_pct).abs() < 1e-9),
            "expected Allow at {allowed_pct}%, got {gate:?}"
        );
    }

    for blocked_pct in [85.0, 85.000_001, 90.0, 100.0, 105.0] {
        let payload = cursor_fixture_with_grok_bot(&json!(blocked_pct))?;
        let runner = StubCodexbar::with_cursor_only(Ok(ok_output(payload)));
        let probe = read_grok_bot_usage(&runner);
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(
            matches!(
                gate,
                BudgetGate::Block(ref d)
                    if d.reason == BudgetBlockReason::GrokBotUsageExceeded
                        && d.grok_bot_used_percent
                            .is_some_and(|v| (v - blocked_pct).abs() < 1e-9)
                        && d.next_budget_reset_at.is_none()
            ),
            "expected GrokBotUsageExceeded at {blocked_pct}%, got {gate:?}"
        );
    }
    Ok(())
}

#[test]
fn runner_errors_nonzero_exits_and_process_failures_yield_unknown_usage_and_block()
-> Result<(), Box<dyn Error>> {
    let policy = BudgetPolicy::default();
    let now = ts("2026-12-15T10:00:00Z")?;
    let valid_low_payload = cursor_fixture_with_grok_bot(&json!(10.0))?;

    let runner_failures: Vec<Result<CommandOutput, RunnerError>> = vec![
        Err(RunnerError::SpawnFailed("codexbar not found".to_owned())),
        Err(RunnerError::TimedOut { timeout_ms: 30_000 }),
        Err(RunnerError::OutputTooLarge {
            limit_bytes: 2 * 1024 * 1024,
        }),
        Err(RunnerError::InvalidUtf8),
        Err(RunnerError::Io("broken pipe".to_owned())),
        Ok(CommandOutput {
            exit_code: Some(1),
            stdout: valid_low_payload.clone(),
            stderr: "error".to_owned(),
        }),
        Ok(CommandOutput {
            exit_code: Some(69),
            stdout: valid_low_payload.clone(),
            stderr: "unavailable".to_owned(),
        }),
        Ok(CommandOutput {
            exit_code: None,
            stdout: valid_low_payload,
            stderr: String::new(),
        }),
    ];

    for result in runner_failures {
        let runner = StubCodexbar::with_cursor_only(result);
        let probe = read_grok_bot_usage(&runner);
        assert!(matches!(probe, GrokBotUsageProbe::Unknown { .. }));
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(matches!(
            gate,
            BudgetGate::Block(ref d)
                if d.reason == BudgetBlockReason::GrokBotUsageUnknown
                    && d.grok_bot_used_percent.is_none()
                    && d.next_budget_reset_at.is_none()
        ));
    }

    let temp = TempDir::new("system-codexbar-probe")?;
    let payload_file = temp.path().join("cursor_low.json");
    fs::write(&payload_file, cursor_fixture_with_grok_bot(&json!(42.0))?)?;

    let ok_bin = temp.path().join("codexbar-ok");
    write_executable(
        &ok_bin,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ] && [ \"$3\" = \"cursor\" ]; then cat '{}'; exit 0; fi\nexit 1\n",
            payload_file.display()
        ),
    )?;
    let sys_ok = read_grok_bot_usage(&SystemCodexbarRunner::with_program(&ok_bin));
    assert!(matches!(
        sys_ok,
        GrokBotUsageProbe::Available(ref r) if (r.used_percent - 42.0).abs() < 1e-9
    ));

    let nonzero_bin = temp.path().join("codexbar-exit69");
    write_executable(
        &nonzero_bin,
        &format!("#!/bin/sh\ncat '{}'\nexit 69\n", payload_file.display()),
    )?;
    assert!(matches!(
        read_grok_bot_usage(&SystemCodexbarRunner::with_program(&nonzero_bin)),
        GrokBotUsageProbe::Unknown { .. }
    ));

    let slow_bin = temp.path().join("codexbar-slow");
    write_executable(&slow_bin, "#!/bin/sh\nexec sleep 30\n")?;
    assert!(matches!(
        read_grok_bot_usage(
            &SystemCodexbarRunner::with_program(&slow_bin).with_timeout(Duration::from_millis(120)),
        ),
        GrokBotUsageProbe::Unknown { .. }
    ));
    Ok(())
}

#[test]
fn malformed_missing_or_duplicate_grok_bot_payloads_yield_unknown_usage_and_block()
-> Result<(), Box<dyn Error>> {
    let policy = BudgetPolicy::default();
    let now = ts("2026-12-15T10:00:00Z")?;

    let mut missing_window: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    if let Some(extras) = missing_window
        .pointer_mut("/0/usage/extraRateWindows")
        .and_then(Value::as_array_mut)
    {
        extras.clear();
    }
    let mut duplicate_window: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    if let Some(extras) = duplicate_window
        .pointer_mut("/0/usage/extraRateWindows")
        .and_then(Value::as_array_mut)
    {
        extras.push(json!({
            "id": GROK_BOT_WINDOW_ID,
            "title": "Duplicate Grok Bot",
            "window": { "usedPercent": 10.0 }
        }));
    }

    let bad_payloads = vec![
        String::new(),
        "   \n\t ".to_owned(),
        "{not json".to_owned(),
        "[]".to_owned(),
        "{}".to_owned(),
        json!([{"provider": "codex", "usage": {"extraRateWindows": [{"id": GROK_BOT_WINDOW_ID, "window": {"usedPercent": 10.0}}]}}]).to_string(),
        json!([{"provider": "cursor", "error": null, "usage": {"extraRateWindows": [{"id": GROK_BOT_WINDOW_ID, "window": {"usedPercent": 10.0}}]}}]).to_string(),
        json!([{"provider": "cursor", "usage": {"error": "stale", "extraRateWindows": [{"id": GROK_BOT_WINDOW_ID, "window": {"usedPercent": 10.0}}]}}]).to_string(),
        json!([{"provider": "cursor", "usage": {}}]).to_string(),
        json!([{"provider": "cursor", "usage": {"extraRateWindows": ["not-an-object"]}}]).to_string(),
        json!([{"provider": "cursor", "usage": {"extraRateWindows": [{"id": GROK_BOT_WINDOW_ID}]}}]).to_string(),
        missing_window.to_string(),
        duplicate_window.to_string(),
        cursor_fixture_with_grok_bot(&json!("40"))?,
        cursor_fixture_with_grok_bot(&json!(null))?,
        cursor_fixture_with_grok_bot(&json!(-0.1))?,
        cursor_fixture_with_grok_bot(&json!(true))?,
    ];

    for payload in bad_payloads {
        assert!(
            parse_grok_bot_usage(&payload).is_err(),
            "expected parse failure for payload: {payload}"
        );
        let runner = StubCodexbar::with_cursor_only(Ok(ok_output(payload)));
        let probe = read_grok_bot_usage(&runner);
        assert!(matches!(probe, GrokBotUsageProbe::Unknown { .. }));
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(matches!(
            gate,
            BudgetGate::Block(ref d) if d.reason == BudgetBlockReason::GrokBotUsageUnknown
        ));
    }
    Ok(())
}

#[test]
fn run_pass_with_budget_blocks_unknown_or_high_usage_and_groups_pending_on_recovery()
-> Result<(), Box<dyn Error>> {
    assert_usage_guard_and_recovery(RunMode::Live)
}

#[test]
fn dry_run_blocks_unknown_or_high_usage_and_simulates_grouped_pending_on_recovery()
-> Result<(), Box<dyn Error>> {
    assert_usage_guard_and_recovery(RunMode::DryRun)
}

fn assert_usage_guard_and_recovery(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let mut h = BudgetRunHarness::new("run-usage-guard", "2026-12-14T08:00:00Z", mode)?;
    let high_usage = StubCodexbar::codex_eligible_with_cursor_usage(Ok(ok_output(CURSOR_USAGE_OK)));
    let unknown_usage = StubCodexbar::codex_eligible_with_cursor_usage(Err(
        RunnerError::SpawnFailed("cursor usage missing".to_owned()),
    ));

    let _ = h.poll_low()?;

    let t1 = h.clock.advance(Duration::from_mins(2))?;
    h.comments.push(comment("c-1", "alice", &t1)?);
    let p1 = h.poll_with(&unknown_usage, &h.dispatcher)?;
    assert_eq!(p1.counters.wakeups, 0);
    assert_eq!(p1.pending_decisions.len(), 1);
    assert!(h.dispatcher.batches().is_empty());
    assert_eq!(
        p1.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageUnknown)
    );
    let roundtrip_p1: RunReport = serde_json::from_str(&serde_json::to_string(&p1)?)?;
    assert_eq!(roundtrip_p1.budget_deferral, p1.budget_deferral);

    let t2 = h.clock.advance(Duration::from_mins(2))?;
    h.comments.push(comment("c-2", "bob", &t2)?);
    let p2 = h.poll_with(&high_usage, &h.dispatcher)?;
    assert_eq!(p2.counters.wakeups, 0);
    assert_eq!(p2.pending_decisions.len(), 2);
    assert!(h.dispatcher.batches().is_empty());
    assert_eq!(
        p2.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );

    if mode == RunMode::Live {
        let _ = h.clock.advance(Duration::from_mins(2))?;
        let failing = RecordingDispatcher::failing("HTTP 503");
        assert!(matches!(
            h.poll_with(&h.low_usage_codexbar, &failing),
            Err(RunError::WebhookRejected { status_code: 503 })
        ));

        let _ = h.clock.advance(Duration::from_mins(2))?;
        let skipping = RecordingDispatcher::skipping();
        let p4 = h.poll_with(&h.low_usage_codexbar, &skipping)?;
        assert_eq!(p4.counters.wakeups, 0);
        assert_eq!(p4.pending_decisions.len(), 2);
    }

    let _ = h.clock.advance(Duration::from_mins(2))?;
    let p5 = h.poll_low()?;
    assert_eq!(p5.counters.wakeups, 1);
    assert_eq!(p5.sent_decisions.len(), 2);
    assert!(p5.budget_deferral.is_none());
    assert!(!serde_json::to_string(&p5)?.contains("budget_deferral"));
    assert_eq!(
        h.dispatcher.batches().len(),
        usize::from(mode == RunMode::Live)
    );
    let persisted = h.store.load_state()?.ok_or("expected state after Monday")?;
    assert_eq!(extract_wakeup_timestamps(&persisted)?.len(), 1);
    Ok(())
}

#[test]
fn live_dispatch_exceeds_former_count_caps_but_keeps_usage_guard_and_debounce()
-> Result<(), Box<dyn Error>> {
    assert_dispatch_exceeds_former_count_caps(RunMode::Live)
}

#[test]
fn dry_run_exceeds_former_count_caps_but_keeps_usage_guard_and_debounce()
-> Result<(), Box<dyn Error>> {
    assert_dispatch_exceeds_former_count_caps(RunMode::DryRun)
}

fn assert_dispatch_exceeds_former_count_caps(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let mut h = BudgetRunHarness::new("reporting-counts", "2026-12-14T08:00:00Z", mode)?;
    let _ = h.poll_low()?;
    for index in 0..4 {
        let at = h.clock.advance(Duration::from_mins(20))?;
        h.comments
            .push(comment(&format!("count-{index}"), "alice", &at)?);
        let sent = h.poll_low()?;
        assert_eq!(sent.counters.wakeups, 1, "wake-up {index}: {sent:?}");
        assert!(sent.budget_deferral.is_none());
        h.record_handled(&sent.sent_decisions, &at)?;
    }
    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    let BudgetGate::Allow { counters, .. } = evaluate_state_budget_gate(
        &persisted,
        &h.clock.now()?,
        &h.low_usage_codexbar,
        &h.policies.budget,
    )?
    else {
        return Err("counts must not block dispatch".into());
    };
    assert_eq!(counters.wakeups_today, 4);
    assert_eq!(counters.wakeups_this_week, 4);
    assert!(counters.wakeups_today > counters.daily_cap);
    assert!(counters.wakeups_this_week > counters.weekly_cap);

    let at = h.clock.advance(Duration::from_mins(20))?;
    h.comments.push(comment("usage-guard", "bob", &at)?);
    let high_usage = StubCodexbar::codex_eligible_with_cursor_usage(Ok(ok_output(
        cursor_fixture_with_grok_bot(&json!(85.0))?,
    )));
    let blocked = h.poll_with(&high_usage, &h.dispatcher)?;
    assert_eq!(blocked.counters.wakeups, 0);
    assert_eq!(
        blocked
            .budget_deferral
            .as_ref()
            .map(|deferral| deferral.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );
    let sent = h.poll_low()?;
    assert_eq!(sent.counters.wakeups, 1);
    h.record_handled(&sent.sent_decisions, &at)?;

    let at = h.clock.advance(Duration::from_mins(2))?;
    h.comments.push(comment("debounced", "carol", &at)?);
    let debounced = h.poll_low()?;
    assert_eq!(debounced.counters.wakeups, 0);
    assert_eq!(
        debounced
            .wakeup_deferral
            .as_ref()
            .map(|deferral| deferral.reason),
        Some(agent_supervisor::run::WakeupBlockReason::Debounce)
    );
    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 5 } else { 0 }
    );
    Ok(())
}

#[test]
fn live_dispatch_exceeds_former_weekly_cap_across_days_and_weeks() -> Result<(), Box<dyn Error>> {
    assert_weekly_counts_do_not_block_dispatch(RunMode::Live)
}

#[test]
fn dry_run_exceeds_former_weekly_cap_across_days_and_weeks() -> Result<(), Box<dyn Error>> {
    assert_weekly_counts_do_not_block_dispatch(RunMode::DryRun)
}

fn assert_weekly_counts_do_not_block_dispatch(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let mut h = BudgetRunHarness::new("weekly-counts", "2026-12-14T08:00:00Z", mode)?;
    let caps = h.policies.budget.compute_caps();
    assert_eq!(caps.weekly_cap, 2);
    assert_eq!(caps.daily_cap, 1);

    let _ = h.poll_low()?;

    let t_mon_1 = h.clock.advance(Duration::from_mins(2))?;
    h.comments.push(comment("c-mon-1", "alice", &t_mon_1)?);
    let mon_sent = h.poll_low()?;
    assert_eq!(mon_sent.counters.wakeups, 1);
    h.record_handled(&mon_sent.sent_decisions, &t_mon_1)?;

    h.clock.set(ts("2026-12-15T08:00:00Z")?)?;
    h.comments
        .push(comment("c-tue-1", "carol", &h.clock.now()?)?);
    let tue_sent = h.poll_low()?;
    assert_eq!(tue_sent.counters.wakeups, 1);
    assert_eq!(tue_sent.sent_decisions.len(), 2);
    assert!(tue_sent.budget_deferral.is_none());
    h.record_handled(&tue_sent.sent_decisions, &h.clock.now()?)?;
    let state = h.store.load_state()?.ok_or("expected Tuesday state")?;
    let tue_kinds: Vec<&str> = state
        .decisions()
        .iter()
        .filter(|d| tue_sent.sent_decisions.contains(d.id()))
        .map(|d| d.kind().as_str())
        .collect();
    assert_eq!(
        tue_kinds
            .iter()
            .filter(|kind| **kind == KIND_PR_COMMENT)
            .count(),
        1
    );
    assert_eq!(
        tue_kinds
            .iter()
            .filter(|kind| **kind == KIND_DECLARED_BLOCKED)
            .count(),
        1
    );

    h.clock.set(ts("2026-12-16T08:00:00Z")?)?;
    let t_wed = h.clock.now()?;
    h.comments.push(comment("c-wed-1", "dave", &t_wed)?);
    let wed_sent = h.poll_low()?;
    assert_eq!(wed_sent.counters.wakeups, 1);
    assert!(wed_sent.budget_deferral.is_none());
    h.record_handled(&wed_sent.sent_decisions, &t_wed)?;

    let persisted = h.store.load_state()?.ok_or("expected persisted state")?;
    let direct = evaluate_state_budget_gate(
        &persisted,
        &ts("2026-12-16T08:05:00Z")?,
        &h.low_usage_codexbar,
        &h.policies.budget,
    )?;
    assert!(matches!(
        direct,
        BudgetGate::Allow { counters, .. } if counters.wakeups_this_week == 3
    ));

    h.clock.set(ts("2026-12-21T08:00:00Z")?)?;
    h.comments
        .push(comment("c-next-mon", "alice", &h.clock.now()?)?);
    let next_mon = h.poll_low()?;
    assert_eq!(next_mon.counters.wakeups, 1);
    assert_eq!(next_mon.sent_decisions.len(), 1);
    assert!(next_mon.budget_deferral.is_none());
    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 4 } else { 0 }
    );
    Ok(())
}

#[test]
fn cli_run_validates_configurable_budget_cost_flags() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("cli-budget-flags")?;
    let (state_dir, path_env) = setup_fake_cli_env(tmp.path())?;

    for cost in ["0.04", "0.06", "0.09"] {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([
                "run",
                "--dry-run",
                "--json",
                "--repo",
                "acme/service",
                "--wakeup-cost-percent",
                cost,
                "--morning-reports-cost-percent",
                "0.20",
                "--state-dir",
            ])
            .arg(&state_dir)
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", &path_env)
            .output()?;
        assert!(
            out.status.success(),
            "expected success for cost={cost}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: RunReport = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report.counters.wakeups, 0);
    }

    for args in [
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent",
            "0",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent=-0.05",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent",
            "NaN",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--morning-reports-cost-percent",
            "150",
        ],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(&args)
            .output()?;
        assert_eq!(out.status.code(), Some(1), "expected exit 1 for {args:?}");
        assert!(out.stdout.is_empty());
        assert!(!out.stderr.is_empty());
    }
    Ok(())
}
