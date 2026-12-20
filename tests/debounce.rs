#[path = "support/planning.rs"]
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

use agent_supervisor::{
    claims::{Clock, ManualClock},
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
    run::{
        AdapterSource, DEFAULT_POLL_INTERVAL, HerdrSource, KIND_CI_FAILURE, KIND_CI_PASSED,
        KIND_DECLARED_BLOCKED, KIND_PR_COMMENT, RunError, RunReport, UtcOffset, WakeupBatch,
        WakeupBlockReason, WakeupDeferral, WakeupDispatcher, WakeupGate, WakeupOutcome,
        WakeupPolicy, WindowTimezone, evaluate_state_wakeup_gate, evaluate_wakeup_gate,
        extract_wakeup_timestamps, is_within_weekday_window,
    },
    state::{
        ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
        CiStatus, Comment, CommitSha, ConsumptionUnit, ExternalId, Forge, NonEmptyText,
        PullRequest, PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId,
        SCHEMA_VERSION, Timestamp,
    },
    store::{DecisionId, DecisionStatus, HandledRecord, RunLockAcquisition, RunMode, StateStore},
};

const HERDR_MIXED_FIXTURE: &str = include_str!("fixtures/herdr/snapshot_mixed_statuses.json");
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
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse(std::iter::repeat_n('a', 40).collect::<String>())?,
        author: ActorId::parse("seb")?,
        updated_at: at.clone(),
        ci_runs,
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

#[test]
fn debounce_delays_only_dispatch_while_2min_polling_detects_reevaluates_and_groups_pending()
-> Result<(), Box<dyn Error>> {
    assert_debounce_groups_reevaluated_pending(RunMode::Live)
}

#[test]
fn dry_run_debounce_uses_persisted_simulations_and_groups_reevaluated_pending()
-> Result<(), Box<dyn Error>> {
    assert_debounce_groups_reevaluated_pending(RunMode::DryRun)
}

fn assert_debounce_groups_reevaluated_pending(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let h = RunHarness::with_mode("debounce-1400-1410", "2026-12-15T13:58:00Z", mode)?;
    let t_base = h.clock.now()?;
    let _ = h.poll_pr(
        vec![ci_run(
            "ci-1",
            "ci",
            1,
            CiStatus::InProgress,
            None,
            &t_base,
        )?],
        Vec::new(),
    )?;

    let t_1400 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_v1_ok = ci_done("ci-1", 1, CiConclusion::Success, &t_1400)?;
    let pass_1400 = h.poll_pr(vec![ci_v1_ok.clone()], Vec::new())?;
    assert_eq!(pass_1400.counters.events_detected, 1);
    assert_eq!(pass_1400.counters.wakeups, 1);
    assert!(pass_1400.wakeup_deferral.is_none());

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let c_1401 = comment("c-1401", "reviewer", &ts("2026-12-15T14:01:00Z")?)?;
    let pass_1402 = h.poll_pr(vec![ci_v1_ok.clone()], vec![c_1401.clone()])?;
    assert_eq!(pass_1402.counters.events_detected, 1);
    assert_eq!(pass_1402.counters.decisions_created, 1);
    assert_eq!(pass_1402.counters.wakeups, 0);
    assert_eq!(pass_1402.pending_decisions.len(), 1);
    assert_eq!(
        pass_1402.wakeup_deferral,
        Some(WakeupDeferral {
            reason: WakeupBlockReason::Debounce,
            next_allowed_at: ts("2026-12-15T14:10:00Z")?,
            wakeups_in_last_hour: 1,
            hourly_cap: 4,
            last_wakeup_at: Some(t_1400.clone()),
        })
    );

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_v2_fail = ci_done(
        "ci-1",
        2,
        CiConclusion::Failure,
        &ts("2026-12-15T14:03:00Z")?,
    )?;
    let pass_1404 = h.poll_pr(
        vec![ci_v1_ok.clone(), ci_v2_fail.clone()],
        vec![c_1401.clone()],
    )?;
    assert_eq!(pass_1404.counters.events_detected, 1);
    assert_eq!(pass_1404.counters.wakeups, 0);
    assert_eq!(pass_1404.pending_decisions.len(), 2);

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_v3_ok = ci_done(
        "ci-1",
        3,
        CiConclusion::Success,
        &ts("2026-12-15T14:05:00Z")?,
    )?;
    let pass_1406 = h.poll_pr(
        vec![ci_v1_ok.clone(), ci_v2_fail.clone(), ci_v3_ok.clone()],
        vec![c_1401.clone()],
    )?;
    assert_eq!(pass_1406.counters.events_detected, 1);
    assert_eq!(pass_1406.counters.decisions_obsoleted, 1);
    assert_eq!(pass_1406.counters.decisions_created, 1);
    assert_eq!(pass_1406.counters.wakeups, 0);

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let pass_1408 = h.poll_pr(
        vec![ci_v1_ok.clone(), ci_v2_fail.clone(), ci_v3_ok.clone()],
        vec![c_1401.clone()],
    )?;
    assert_eq!(pass_1408.counters.wakeups, 0);
    assert_eq!(pass_1408.pending_decisions.len(), 2);

    let t_1410 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    assert_eq!(t_1410, ts("2026-12-15T14:10:00Z")?);
    let pass_1410 = h.poll_pr(vec![ci_v1_ok, ci_v2_fail, ci_v3_ok], vec![c_1401])?;
    assert_eq!(pass_1410.counters.wakeups, 1);
    assert_eq!(pass_1410.sent_decisions.len(), 2);
    assert!(pass_1410.pending_decisions.is_empty());

    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 2 } else { 0 }
    );
    let state = h.store.load_state()?.ok_or("expected persisted state")?;
    let second_kinds: Vec<&str> = state
        .decisions()
        .iter()
        .filter(|d| pass_1410.sent_decisions.contains(d.id()))
        .map(|d| d.kind().as_str())
        .collect();
    assert!(second_kinds.contains(&KIND_PR_COMMENT));
    assert!(second_kinds.contains(&KIND_CI_PASSED));
    assert!(!second_kinds.contains(&KIND_CI_FAILURE));

    assert_eq!(extract_wakeup_timestamps(&state)?, vec![t_1400, t_1410]);
    assert!(
        state
            .history()
            .iter()
            .any(|d| d.kind().as_str() == KIND_CI_FAILURE && d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn issue_22_sequence_detects_four_events_sends_two_batches_and_never_relays_stale_ci()
-> Result<(), Box<dyn Error>> {
    let h = RunHarness::new("issue-22", "2026-12-15T13:58:00Z")?;
    let baseline_at = h.clock.now()?;
    let baseline = h.poll_pr(
        vec![ci_run(
            "ci-1",
            "ci",
            1,
            CiStatus::InProgress,
            None,
            &baseline_at,
        )?],
        Vec::new(),
    )?;
    assert_eq!(
        baseline.counters,
        agent_supervisor::run::RunCounters::default()
    );

    let mut ci_runs = Vec::new();
    let mut comments = Vec::new();
    let mut reports = Vec::new();
    for (time, ci_change, expected) in [
        (
            "14:00:00",
            Some((1, CiConclusion::Success)),
            [1, 0, 1, 0, 1],
        ),
        ("14:01:00", None, [1, 1, 0, 0, 0]),
        (
            "14:03:00",
            Some((2, CiConclusion::Failure)),
            [1, 2, 0, 0, 0],
        ),
        (
            "14:05:00",
            Some((3, CiConclusion::Success)),
            [1, 2, 0, 1, 0],
        ),
        ("14:09:59.999999999", None, [0, 2, 0, 0, 0]),
        ("14:10:00", None, [0, 0, 2, 0, 1]),
        ("14:12:00", None, [0, 0, 0, 0, 0]),
    ] {
        h.clock.set(ts(&format!("2026-12-15T{time}Z"))?)?;
        let now = h.clock.now()?;
        if let Some((attempt, conclusion)) = ci_change {
            ci_runs.push(ci_done("ci-1", attempt, conclusion, &now)?);
        }
        if time == "14:01:00" {
            comments.push(comment("c-1401", "reviewer", &now)?);
        }
        let report = h.poll_pr(ci_runs.clone(), comments.clone())?;
        assert_eq!(
            [
                report.counters.events_detected,
                report.pending_decisions.len(),
                report.sent_decisions.len(),
                report.counters.decisions_obsoleted,
                report.counters.wakeups,
            ],
            expected,
            "unexpected events/pending/sent/obsoleted/wakeups at {time}"
        );
        if !report.pending_decisions.is_empty() {
            let deferral = report.wakeup_deferral.as_ref().ok_or("expected debounce")?;
            assert_eq!(deferral.reason, WakeupBlockReason::Debounce);
            assert_eq!(deferral.next_allowed_at, ts("2026-12-15T14:10:00Z")?);
        }
        reports.push(report);
    }

    let events: Vec<String> = reports
        .iter()
        .flat_map(|report| &report.new_events)
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        events,
        [
            "github:acme/service#42:ci=ci-1:attempt=1:success",
            "github:acme/service#42:comment=c-1401",
            "github:acme/service#42:ci=ci-1:attempt=2:failure",
            "github:acme/service#42:ci=ci-1:attempt=3:success",
        ]
    );
    assert_eq!(
        reports
            .iter()
            .map(|report| report.counters.wakeups)
            .sum::<usize>(),
        2
    );
    assert_issue_22_deliveries(&h)
}

fn assert_issue_22_deliveries(h: &RunHarness) -> Result<(), Box<dyn Error>> {
    let batches = h.dispatcher.batches();
    assert_eq!(batches.len(), 2);
    for (batch, at, expected_events) in [
        (
            batches.first().ok_or("expected first batch")?,
            "14:00:00",
            vec!["github:acme/service#42:ci=ci-1:attempt=1:success"],
        ),
        (
            batches.get(1).ok_or("expected grouped batch")?,
            "14:10:00",
            vec![
                "github:acme/service#42:ci=ci-1:attempt=3:success",
                "github:acme/service#42:comment=c-1401",
            ],
        ),
    ] {
        assert_eq!(batch.evaluated_at, ts(&format!("2026-12-15T{at}Z"))?);
        assert_eq!(batch.decisions.len(), expected_events.len());
        let mut sent_events: Vec<String> = batch
            .decisions
            .iter()
            .flat_map(agent_supervisor::store::DecisionRecord::event_ids)
            .map(ToString::to_string)
            .collect();
        sent_events.sort();
        assert_eq!(sent_events, expected_events);
    }
    let stale_actions = batches
        .iter()
        .flat_map(|batch| &batch.decisions)
        .filter(|decision| decision.kind().as_str() == KIND_CI_FAILURE)
        .count();
    assert_eq!(stale_actions, 0);

    let state = h.store.load_state()?.ok_or("expected persisted state")?;
    assert_eq!(
        extract_wakeup_timestamps(&state)?,
        vec![ts("2026-12-15T14:00:00Z")?, ts("2026-12-15T14:10:00Z")?]
    );
    assert_eq!(state.history().len(), 1);
    let obsolete = state
        .history()
        .first()
        .ok_or("expected archived CI failure")?;
    assert_eq!(obsolete.kind().as_str(), KIND_CI_FAILURE);
    assert_eq!(obsolete.status(), DecisionStatus::Obsolete);
    assert_eq!(
        obsolete
            .transitions()
            .iter()
            .map(|transition| (transition.from(), transition.to()))
            .collect::<Vec<_>>(),
        vec![(DecisionStatus::Pending, DecisionStatus::Obsolete)]
    );
    assert_eq!(state.decisions().len(), 3);
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.status() == DecisionStatus::Sent)
    );
    Ok(())
}

#[test]
fn debounce_enforces_exact_10_minute_boundary_and_deduplicates_instant_formats()
-> Result<(), Box<dyn Error>> {
    let policy = WakeupPolicy::default();
    let history = vec![ts("2026-12-15T14:00:00.500Z")?];

    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T14:10:00.499999999Z",
        &history,
        &policy,
        WakeupBlockReason::Debounce,
        "2026-12-15T14:10:00.5Z",
    )?;

    let duplicate_instant_history = vec![
        ts("2026-12-15T10:00:00Z")?,
        ts("2026-12-15T10:00:00.0Z")?,
        ts("2026-12-15T10:00:00.000000000Z")?,
    ];
    let gate = evaluate_wakeup_gate(
        &ts("2026-12-15T10:10:00Z")?,
        &duplicate_instant_history,
        &policy,
    )?;
    assert_eq!(
        gate,
        WakeupGate::Allow {
            wakeups_in_last_hour: 1,
            hourly_cap: 4,
            last_wakeup_at: Some(ts("2026-12-15T10:00:00Z")?),
        }
    );
    Ok(())
}

#[test]
fn hourly_cap_of_4_blocks_fifth_wakeup_and_releases_grouped_pending_after_rolling_hour()
-> Result<(), Box<dyn Error>> {
    assert_hourly_cap(RunMode::Live)
}

#[test]
fn dry_run_hourly_cap_counts_persisted_simulations() -> Result<(), Box<dyn Error>> {
    assert_hourly_cap(RunMode::DryRun)
}

fn assert_hourly_cap(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let h = RunHarness::with_mode("hourly-cap-4", "2026-12-15T09:58:00Z", mode)?;
    let mut comments = Vec::new();
    let _ = h.poll_pr(Vec::new(), comments.clone())?;

    for step in 0..4_u32 {
        let delta = if step == 0 {
            Duration::from_mins(2)
        } else {
            Duration::from_mins(10)
        };
        let now = h.clock.advance(delta)?;
        comments.push(comment(&format!("c-cap-{step}"), "alice", &now)?);
        let report = h.poll_pr(Vec::new(), comments.clone())?;
        assert_eq!(report.counters.wakeups, 1);
        h.record_handled(&report.sent_decisions, &now)?;
    }

    let t_1040 = h.clock.advance(Duration::from_mins(10))?;
    assert_eq!(t_1040, ts("2026-12-15T10:40:00Z")?);
    comments.push(comment("c-cap-4", "alice", &t_1040)?);
    let pass_1040 = h.poll_pr(Vec::new(), comments.clone())?;
    assert_eq!(pass_1040.counters.events_detected, 1);
    assert_eq!(pass_1040.counters.wakeups, 0);
    assert_eq!(pass_1040.pending_decisions.len(), 1);
    assert_eq!(
        pass_1040.wakeup_deferral,
        Some(WakeupDeferral {
            reason: WakeupBlockReason::HourlyCap,
            next_allowed_at: ts("2026-12-15T11:00:00Z")?,
            wakeups_in_last_hour: 4,
            hourly_cap: 4,
            last_wakeup_at: Some(ts("2026-12-15T10:30:00Z")?),
        })
    );

    let t_1050 = h.clock.advance(Duration::from_mins(10))?;
    comments.push(comment("c-cap-5", "bob", &t_1050)?);
    let pass_1050 = h.poll_pr(Vec::new(), comments.clone())?;
    assert_eq!(pass_1050.counters.wakeups, 0);
    assert_eq!(pass_1050.pending_decisions.len(), 2);

    let t_1059 = h.clock.advance(Duration::from_secs(9 * 60 + 59))?;
    assert_eq!(t_1059, ts("2026-12-15T10:59:59Z")?);
    assert_eq!(h.poll_pr(Vec::new(), comments.clone())?.counters.wakeups, 0);

    let t_1100 = h.clock.advance(Duration::from_secs(1))?;
    assert_eq!(t_1100, ts("2026-12-15T11:00:00Z")?);
    let pass_1100 = h.poll_pr(Vec::new(), comments)?;
    assert_eq!(pass_1100.counters.wakeups, 1);
    assert_eq!(pass_1100.sent_decisions.len(), 2);
    assert!(pass_1100.pending_decisions.is_empty());
    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 5 } else { 0 }
    );
    Ok(())
}

#[test]
fn hourly_cap_is_independent_of_debounce_and_prevents_clock_hour_boundary_burst()
-> Result<(), Box<dyn Error>> {
    let zero_debounce_policy = WakeupPolicy::default().with_min_interval(Duration::ZERO)?;
    let burst_history = vec![
        ts("2026-12-15T10:00:00Z")?,
        ts("2026-12-15T10:01:00Z")?,
        ts("2026-12-15T10:02:00Z")?,
        ts("2026-12-15T10:03:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:04:00Z",
        &burst_history,
        &zero_debounce_policy,
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:00:00Z",
    )?;

    let high_cap_policy = WakeupPolicy::default().with_max_wakeups_per_hour(10)?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:09:59Z",
        &[ts("2026-12-15T10:00:00Z")?],
        &high_cap_policy,
        WakeupBlockReason::Debounce,
        "2026-12-15T10:10:00Z",
    )?;

    let cross_hour_history = vec![
        ts("2026-12-15T10:30:00Z")?,
        ts("2026-12-15T10:40:00Z")?,
        ts("2026-12-15T10:50:00Z")?,
        ts("2026-12-15T11:00:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T11:10:00Z",
        &cross_hour_history,
        &WakeupPolicy::default(),
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:30:00Z",
    )?;
    Ok(())
}

#[test]
fn weekday_window_08_to_18_blocks_evenings_and_weekends_while_preserving_and_reevaluating_pending()
-> Result<(), Box<dyn Error>> {
    assert_weekday_window(RunMode::Live)
}

#[test]
fn dry_run_weekday_window_preserves_and_reevaluates_pending() -> Result<(), Box<dyn Error>> {
    assert_weekday_window(RunMode::DryRun)
}

fn assert_weekday_window(mode: RunMode) -> Result<(), Box<dyn Error>> {
    let h = RunHarness::with_mode("weekday-window", "2026-12-18T17:58:00Z", mode)?;
    let t_base = h.clock.now()?;
    let _ = h.poll_pr(
        vec![ci_run(
            "ci-w",
            "ci",
            1,
            CiStatus::InProgress,
            None,
            &t_base,
        )?],
        Vec::new(),
    )?;

    let t_fri_in = h.clock.advance(Duration::from_secs(119))?;
    assert_eq!(t_fri_in, ts("2026-12-18T17:59:59Z")?);
    let c_fri_in = comment("c-fri-in", "alice", &t_fri_in)?;
    let pass_fri_in = h.poll_pr(Vec::new(), vec![c_fri_in.clone()])?;
    assert_eq!(pass_fri_in.counters.wakeups, 1);
    h.record_handled(&pass_fri_in.sent_decisions, &t_fri_in)?;

    let t_fri_1800 = h.clock.advance(Duration::from_secs(1))?;
    let c_fri_after = comment("c-fri-1800", "bob", &t_fri_1800)?;
    let pass_fri_1800 = h.poll_pr(Vec::new(), vec![c_fri_in.clone(), c_fri_after.clone()])?;
    assert_eq!(pass_fri_1800.counters.wakeups, 0);
    assert_eq!(
        pass_fri_1800.wakeup_deferral,
        Some(WakeupDeferral {
            reason: WakeupBlockReason::OutsideWindow,
            next_allowed_at: ts("2026-12-21T08:00:00Z")?,
            wakeups_in_last_hour: 1,
            hourly_cap: 4,
            last_wakeup_at: Some(t_fri_in),
        })
    );

    h.clock.set(ts("2026-12-19T12:00:00Z")?)?;
    let ci_sat_fail = ci_run(
        "ci-w",
        "ci",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        &h.clock.now()?,
    )?;
    let pass_sat = h.poll_pr(
        vec![ci_sat_fail.clone()],
        vec![c_fri_in.clone(), c_fri_after.clone()],
    )?;
    assert_eq!(pass_sat.counters.wakeups, 0);
    assert_eq!(pass_sat.pending_decisions.len(), 5);

    h.clock.set(ts("2026-12-20T15:00:00Z")?)?;
    let ci_sun_ok = ci_run(
        "ci-w",
        "ci",
        2,
        CiStatus::Completed,
        Some(CiConclusion::Success),
        &h.clock.now()?,
    )?;
    let pass_sun = h.poll_pr(
        vec![ci_sat_fail.clone(), ci_sun_ok.clone()],
        vec![c_fri_in.clone(), c_fri_after.clone()],
    )?;
    assert_eq!(pass_sun.counters.decisions_obsoleted, 1);
    assert_eq!(pass_sun.counters.wakeups, 0);

    h.clock.set(ts("2026-12-21T07:59:59Z")?)?;
    let pass_mon_early = h.poll_pr(
        vec![ci_sat_fail.clone(), ci_sun_ok.clone()],
        vec![c_fri_in.clone(), c_fri_after.clone()],
    )?;
    assert_eq!(pass_mon_early.counters.wakeups, 0);

    let t_mon_open = h.clock.advance(Duration::from_secs(1))?;
    assert_eq!(t_mon_open, ts("2026-12-21T08:00:00Z")?);
    let pass_mon_open = h.poll_pr(vec![ci_sat_fail, ci_sun_ok], vec![c_fri_in, c_fri_after])?;
    assert_eq!(pass_mon_open.counters.wakeups, 1);
    assert_eq!(pass_mon_open.sent_decisions.len(), 3);

    assert_eq!(
        h.dispatcher.batches().len(),
        if mode == RunMode::Live { 2 } else { 0 }
    );
    let state = h.store.load_state()?.ok_or("expected persisted state")?;
    let monday_kinds: Vec<&str> = state
        .decisions()
        .iter()
        .filter(|d| pass_mon_open.sent_decisions.contains(d.id()))
        .map(|d| d.kind().as_str())
        .collect();
    assert!(monday_kinds.contains(&KIND_PR_COMMENT));
    assert!(monday_kinds.contains(&KIND_CI_PASSED));
    assert_eq!(
        monday_kinds
            .iter()
            .filter(|kind| **kind == KIND_DECLARED_BLOCKED)
            .count(),
        1
    );
    assert!(!monday_kinds.contains(&KIND_CI_FAILURE));
    Ok(())
}

#[test]
fn weekday_window_calendar_bounds_handle_leap_years_and_all_days() -> Result<(), Box<dyn Error>> {
    let policy = WakeupPolicy::default();
    for (stamp, expected) in [
        ("2024-02-29T07:59:59Z", false),
        ("2024-02-29T08:00:00Z", true),
        ("2024-02-29T17:59:59.999999999Z", true),
        ("2024-02-29T18:00:00Z", false),
        ("2000-01-01T12:00:00Z", false),
        ("2026-01-01T08:00:00Z", true),
        ("2026-12-14T08:00:00Z", true),
        ("2026-12-19T08:00:00Z", false),
        ("2026-12-20T12:00:00Z", false),
    ] {
        assert_eq!(
            is_within_weekday_window(&ts(stamp)?, &policy)?,
            expected,
            "unexpected window result for {stamp}"
        );
    }
    Ok(())
}

#[test]
fn timezone_fixed_offset_and_europe_paris_dst_compute_exact_window_and_next_allowed()
-> Result<(), Box<dyn Error>> {
    let paris = WakeupPolicy::default().with_timezone(WindowTimezone::EuropeParis);
    assert!(!is_within_weekday_window(
        &ts("2026-12-15T06:59:59Z")?,
        &paris
    )?);
    assert!(is_within_weekday_window(
        &ts("2026-12-15T07:00:00Z")?,
        &paris
    )?);
    assert!(is_within_weekday_window(
        &ts("2026-12-15T16:59:59Z")?,
        &paris
    )?);
    assert!(!is_within_weekday_window(
        &ts("2026-12-15T17:00:00Z")?,
        &paris
    )?);

    assert!(!is_within_weekday_window(
        &ts("2026-07-15T05:59:59Z")?,
        &paris
    )?);
    assert!(is_within_weekday_window(
        &ts("2026-07-15T06:00:00Z")?,
        &paris
    )?);
    assert!(is_within_weekday_window(
        &ts("2026-07-15T15:59:59Z")?,
        &paris
    )?);
    assert!(!is_within_weekday_window(
        &ts("2026-07-15T16:00:00Z")?,
        &paris
    )?);

    assert_deferral_unlocks_at_next_allowed(
        "2026-03-27T17:00:00Z",
        &[],
        &paris,
        WakeupBlockReason::OutsideWindow,
        "2026-03-30T06:00:00Z",
    )?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-03-29T00:30:00Z",
        &[],
        &paris,
        WakeupBlockReason::OutsideWindow,
        "2026-03-30T06:00:00Z",
    )?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-10-23T16:00:00Z",
        &[],
        &paris,
        WakeupBlockReason::OutsideWindow,
        "2026-10-26T07:00:00Z",
    )?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-10-25T00:30:00Z",
        &[],
        &paris,
        WakeupBlockReason::OutsideWindow,
        "2026-10-26T07:00:00Z",
    )?;

    let nyc_fixed = WakeupPolicy::default()
        .with_timezone(WindowTimezone::Fixed(UtcOffset::from_minutes(-300)?));
    assert!(!is_within_weekday_window(
        &ts("2026-12-21T01:00:00Z")?,
        &nyc_fixed
    )?);
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-21T01:00:00Z",
        &[],
        &nyc_fixed,
        WakeupBlockReason::OutsideWindow,
        "2026-12-21T13:00:00Z",
    )?;
    Ok(())
}

#[test]
fn combined_guards_and_window_rollover_compute_exact_next_allowed_at() -> Result<(), Box<dyn Error>>
{
    let policy = WakeupPolicy::default();

    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T17:58:00Z",
        &[ts("2026-12-15T17:55:00Z")?],
        &policy,
        WakeupBlockReason::Debounce,
        "2026-12-16T08:00:00Z",
    )?;

    let four_morning = vec![
        ts("2026-12-15T10:00:00Z")?,
        ts("2026-12-15T10:10:00Z")?,
        ts("2026-12-15T10:20:00Z")?,
        ts("2026-12-15T10:30:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:35:00Z",
        &four_morning,
        &policy,
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:00:00Z",
    )?;

    let four_late_friday = vec![
        ts("2026-12-18T17:10:00Z")?,
        ts("2026-12-18T17:20:00Z")?,
        ts("2026-12-18T17:30:00Z")?,
        ts("2026-12-18T17:40:00Z")?,
    ];
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-18T17:50:00Z",
        &four_late_friday,
        &policy,
        WakeupBlockReason::HourlyCap,
        "2026-12-21T08:00:00Z",
    )?;

    let stricter_cap = policy.with_max_wakeups_per_hour(2)?;
    assert_deferral_unlocks_at_next_allowed(
        "2026-12-15T10:40:00Z",
        &four_morning,
        &stricter_cap,
        WakeupBlockReason::HourlyCap,
        "2026-12-15T11:20:00Z",
    )?;
    Ok(())
}

#[test]
fn unrouted_skipped_and_failed_dispatches_do_not_consume_debounce_or_cap()
-> Result<(), Box<dyn Error>> {
    let h = RunHarness::new("non-consuming-passes", "2026-12-15T10:00:00Z")?;
    let policy = WakeupPolicy::default();
    let _ = h.poll_pr(Vec::new(), Vec::new())?;

    let t1 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let c1 = comment("c-1", "alice", &t1)?;
    let unrouted = h.poll_custom(
        Vec::new(),
        vec![c1.clone()],
        &StubCodexbar::all_unavailable(),
        &RecordingDispatcher::accepting(),
        &policy,
    )?;
    assert_eq!(unrouted.counters.wakeups, 0);
    assert!(unrouted.wakeup_deferral.is_none());

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let skipped = h.poll_custom(
        Vec::new(),
        vec![c1.clone()],
        &h.codexbar,
        &RecordingDispatcher::skipping(),
        &policy,
    )?;
    assert_eq!(skipped.counters.wakeups, 0);

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let failed = h.poll_custom(
        Vec::new(),
        vec![c1.clone()],
        &h.codexbar,
        &RecordingDispatcher::failing("HTTP 503"),
        &policy,
    );
    assert!(failed.is_err());

    let _ = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let sent = h.poll_pr(Vec::new(), vec![c1])?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(sent.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn wakeup_history_persists_across_handled_requeue_and_suppresses_obsolete_wakeups()
-> Result<(), Box<dyn Error>> {
    let h = RunHarness::new("history-lifecycle", "2026-12-15T10:00:00Z")?;
    let policy = WakeupPolicy::default();
    let _ = h.poll_pr(Vec::new(), Vec::new())?;

    let t1 = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let c1 = comment("c-1", "alice", &t1)?;
    let c2 = comment("c-2", "bob", &t1)?;
    let sent = h.poll_pr(Vec::new(), vec![c1.clone(), c2.clone()])?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(sent.sent_decisions.len(), 2);

    {
        let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
            return Err("expected lock".into());
        };
        let mut state = lock.load_state()?.ok_or("expected state")?;
        let d1 = sent.sent_decisions.first().ok_or("missing d1")?.clone();
        let d2 = sent.sent_decisions.get(1).ok_or("missing d2")?.clone();
        let claim = NonZeroU64::new(1).ok_or("non-zero")?;
        state.mark_decision_handled(&d1, t1.clone(), Some(claim), None)?;
        state.requeue_decision_pending(
            &d2,
            ts("2026-12-15T10:32:00Z")?,
            NonEmptyText::parse("Lease expired without action")?,
        )?;
        lock.save_state(&state)?;
        lock.release()?;
    }

    let state = h.store.load_state()?.ok_or("expected state")?;
    assert_eq!(extract_wakeup_timestamps(&state)?, vec![t1.clone()]);
    assert!(matches!(
        evaluate_state_wakeup_gate(&state, &ts("2026-12-15T10:11:59Z")?, &policy)?,
        WakeupGate::Defer(WakeupDeferral {
            reason: WakeupBlockReason::Debounce,
            wakeups_in_last_hour: 1,
            ..
        })
    ));

    h.clock.set(ts("2026-12-15T10:40:00Z")?)?;
    let t_resend = h.clock.now()?;
    let resend = h.poll_pr(Vec::new(), vec![c1.clone(), c2])?;
    assert_eq!(resend.counters.wakeups, 1);
    assert_eq!(resend.sent_decisions.len(), 1);
    let after_resend = h.store.load_state()?.ok_or("expected state")?;
    assert_eq!(
        extract_wakeup_timestamps(&after_resend)?,
        vec![t1, t_resend]
    );

    let t_fail_ci = h.clock.advance(DEFAULT_POLL_INTERVAL)?;
    let ci_bad = ci_run(
        "ci-obs",
        "ci",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        &t_fail_ci,
    )?;
    let deferred_bad = h.poll_pr(vec![ci_bad], vec![c1.clone()])?;
    assert_eq!(deferred_bad.counters.wakeups, 0);
    assert_eq!(deferred_bad.pending_decisions.len(), 1);

    let _ = h.clock.advance(Duration::from_mins(10))?;
    let cleared = h.poll_pr(Vec::new(), vec![c1])?;
    assert_eq!(cleared.counters.decisions_obsoleted, 1);
    assert_eq!(cleared.counters.wakeups, 0);
    assert!(cleared.pending_decisions.is_empty());
    assert!(cleared.wakeup_deferral.is_none());
    assert_eq!(h.dispatcher.batches().len(), 2);
    Ok(())
}

#[test]
fn invalid_policy_and_future_wakeup_timestamps_fail_closed() -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        UtcOffset::from_minutes(-841),
        Err(RunError::InvalidConfig { .. })
    ));
    assert!(matches!(
        UtcOffset::from_minutes(841),
        Err(RunError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_max_wakeups_per_hour(0),
        Err(RunError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_hourly_window(Duration::ZERO),
        Err(RunError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_weekday_hours(18, 18),
        Err(RunError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_weekday_hours(18, 8),
        Err(RunError::InvalidConfig { .. })
    ));
    assert!(matches!(
        WakeupPolicy::default().with_weekday_hours(8, 25),
        Err(RunError::InvalidConfig { .. })
    ));

    let future_history = vec![ts("2026-12-15T14:05:00Z")?];
    assert!(matches!(
        evaluate_wakeup_gate(
            &ts("2026-12-15T14:00:00Z")?,
            &future_history,
            &WakeupPolicy::default(),
        ),
        Err(RunError::ClockRegression { .. })
    ));
    Ok(())
}
