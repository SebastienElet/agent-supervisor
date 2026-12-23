use std::{
    cell::Cell,
    error::Error,
    fs,
    num::NonZeroU32,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, ConsumptionUnit,
    ExternalId, HerdrId, NativeEventId, NonEmptyText, RepositoryId, SCHEMA_VERSION,
    SESSION_EVENT_SCHEMA_VERSION, SafeErrorClass, SchedulingMetadata, SessionEventKind,
    SessionEventRecord, SessionEventRecordInput, SessionEventSource, SessionId, Ticket,
    TicketInput, TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    herdr::{
        AgentSnapshot, AgentSnapshotInput, HerdrError, HerdrSnapshot, HerdrSnapshotInput,
        SnapshotCounters,
    },
    route::{CodexbarRunner, GuardWindow, Provider},
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{
        AdapterSource, BlockedConfig, DisabledWakeupDispatcher, HerdrSource, RunError,
        RunPassOptions, WakeupBatch, WakeupDispatcher, WakeupOutcome, execute_run_pass,
        sources::{RunSources, SourceOverrides},
    },
};
use agent_supervisor_store::{
    session_events::{SessionEventConfig, write_record},
    store::{RunMode, StateStore},
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agent-supervisor-it-events-{label}-{}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn nz32(n: u32) -> Result<NonZeroU32, Box<dyn Error>> {
    NonZeroU32::new(n).ok_or_else(|| "expected non-zero u32".into())
}

struct StaticHerdr(HerdrSnapshot);

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.0.clone())
    }
}

struct StaticAdapter(AdapterResult);

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct StaticCodexbar;

impl CodexbarRunner for StaticCodexbar {
    fn run_usage(&self, _provider: Provider) -> Result<CommandOutput, RunnerError> {
        Err(RunnerError::SpawnFailed("stub codexbar".to_owned()))
    }

    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Err(RunnerError::SpawnFailed("stub codexbar".to_owned()))
    }
}

struct CountingDispatcher {
    calls: Cell<usize>,
}

impl CountingDispatcher {
    const fn new() -> Self {
        Self {
            calls: Cell::new(0),
        }
    }

    const fn count(&self) -> usize {
        self.calls.get()
    }
}

impl WakeupDispatcher for CountingDispatcher {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.calls.set(self.calls.get().saturating_add(1));
        Ok(WakeupOutcome::Sent)
    }
}

fn herdr_with_agent(
    terminal: &str,
    status: AgentStatus,
    state_change_seq: u64,
    completion_seq: Option<u64>,
) -> Result<HerdrSnapshot, Box<dyn Error>> {
    let agent = AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal)?,
        workspace_id: HerdrId::parse("ws-1")?,
        tab_id: HerdrId::parse("tab-1")?,
        pane_id: HerdrId::parse("pane-1")?,
        agent: Some(NonEmptyText::parse("claude")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq,
        completion_seq,
        issue_key: Some(TicketKey::parse("acme/api#10")?),
        repository: Some(RepositoryId::parse("acme/api")?),
    });
    let counters = SnapshotCounters {
        workspaces: 1,
        tabs: 1,
        panes: 1,
        agents: 1,
        idle: u64::from(status == AgentStatus::Idle),
        working: u64::from(status == AgentStatus::Working),
        blocked: u64::from(status == AgentStatus::Blocked),
        done: u64::from(status == AgentStatus::Done),
        unknown: u64::from(status == AgentStatus::Unknown),
    };
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.0")?,
        protocol: nz32(1)?,
        counters,
        agents: vec![agent],
        active_issue_sessions: vec![TicketKey::parse("acme/api#10")?],
    })?)
}

fn github_with_ticket(
    collected_at: &str,
    has_open_pr: bool,
) -> Result<AdapterResult, Box<dyn Error>> {
    let ticket = Ticket::new(TicketInput {
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse("10")?,
        key: TicketKey::parse("acme/api#10")?,
        title: NonEmptyText::parse("Ingest native events")?,
        state: TicketState::parse("open")?,
        coordinator: None,
        updated_at: Timestamp::parse("2026-12-23T09:00:00Z")?,
        has_open_pull_request: has_open_pr,
        comments: Vec::new(),
        scheduling: SchedulingMetadata::default(),
    })?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: Timestamp::parse(collected_at)?,
        pull_requests: Vec::new(),
        tickets: vec![ticket],
        partial_errors: Vec::new(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            1,
            Some(4999),
            Some(5000),
            None,
        )?,
    })?)
}

fn make_record(
    event_id: &str,
    session: &str,
    terminal_id: Option<&str>,
    attempt: u32,
    timestamp: &str,
    kind: SessionEventKind,
    error_class: SafeErrorClass,
) -> Result<SessionEventRecord, Box<dyn Error>> {
    Ok(SessionEventRecord::new(SessionEventRecordInput {
        schema_version: SESSION_EVENT_SCHEMA_VERSION,
        event_id: NativeEventId::parse(event_id)?,
        source: SessionEventSource::ClaudeCode,
        session: SessionId::parse(session)?,
        terminal_id: terminal_id.map(HerdrId::parse).transpose()?,
        attempt: nz32(attempt)?,
        timestamp: Timestamp::parse(timestamp)?,
        kind,
        error_class,
        token_usage: None,
    })?)
}

fn run_with_config(
    store: &StateStore,
    now: &str,
    herdr: &HerdrSnapshot,
    adapter: &AdapterResult,
    planning: &PlanPolicy,
    dispatcher: &dyn WakeupDispatcher,
    session_events: SessionEventConfig,
) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
    let wakeup = WakeupPolicy::default();
    let herdr_source = StaticHerdr(herdr.clone());
    let adapter_source = StaticAdapter(adapter.clone());
    let adapters: [&dyn AdapterSource; 1] = [&adapter_source];
    execute_run_pass(
        store,
        Timestamp::parse(now).map_err(RunError::Validation)?,
        &herdr_source,
        &adapters,
        &StaticCodexbar,
        dispatcher,
        RunPassOptions {
            planning,
            cleanup: None,
            incidents: None,
            self_update: None,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            policy: &wakeup,
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
            session_events,
        },
    )
}

#[test]
fn crash_during_ingestion_safely_replays_before_and_after_commit() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("crash-replay")?;
    let store = StateStore::new(&root, RunMode::Live);
    let planning = PlanPolicy::default();
    let herdr = herdr_with_agent("term-1", AgentStatus::Working, 2, None)?;
    let adapter = github_with_ticket("2026-12-23T10:00:00Z", false)?;

    // Baseline pass.
    run_with_config(
        &store,
        "2026-12-23T10:00:00Z",
        &herdr,
        &adapter,
        &planning,
        &DisabledWakeupDispatcher,
        SessionEventConfig::default(),
    )?;

    // Simulate crash BEFORE state commit: valid spool record + interrupted temp files exist,
    // while state.json still holds pre-ingestion baseline.
    let e1 = make_record(
        "evt-crash-1",
        "sess-crash",
        Some("term-1"),
        1,
        "2026-12-23T10:02:00Z",
        SessionEventKind::ToolFailure,
        SafeErrorClass::NetworkError,
    )?;
    write_record(store.paths(), &e1)?;
    let spool_dir = store.paths().session_events_dir();
    fs::write(spool_dir.join(".event.tmp.4242.0"), b"{\"partial\":")?;
    fs::write(
        store.paths().state_dir().join(".state.json.tmp.4242.0"),
        b"{\"interrupted\":",
    )?;

    let replay_before_commit = run_with_config(
        &store,
        "2026-12-23T10:03:00Z",
        &herdr,
        &adapter,
        &planning,
        &DisabledWakeupDispatcher,
        SessionEventConfig::default(),
    )?;
    assert_eq!(
        replay_before_commit
            .session_events
            .as_ref()
            .map(|r| r.ingested),
        Some(1)
    );
    assert!(!spool_dir.join(".event.tmp.4242.0").exists());
    assert!(!spool_dir.join("evt-crash-1.json").exists());

    // Simulate crash AFTER state commit BEFORE spool acknowledgement: the same spool file is still
    // present on disk when the next pass starts.
    write_record(store.paths(), &e1)?;
    let replay_after_commit = run_with_config(
        &store,
        "2026-12-23T10:04:00Z",
        &herdr,
        &adapter,
        &planning,
        &DisabledWakeupDispatcher,
        SessionEventConfig::default(),
    )?;
    let summary = replay_after_commit
        .session_events
        .as_ref()
        .ok_or("expected summary")?;
    assert_eq!(summary.ingested, 0);
    assert_eq!(summary.duplicate, 1);
    assert!(!spool_dir.join("evt-crash-1.json").exists());

    let persisted = store.load_state()?.ok_or("state missing")?;
    let obs = persisted
        .planning()
        .session_events
        .sessions
        .get(&SessionId::parse("sess-crash")?)
        .ok_or("missing session")?;
    assert_eq!(obs.tool_failures, 1);

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn missing_hooks_and_disabled_config_preserve_snapshot_behavior() -> Result<(), Box<dyn Error>> {
    let root_a = temp_dir("missing-hooks-a")?;
    let root_b = temp_dir("disabled-hooks-b")?;
    let store_a = StateStore::new(&root_a, RunMode::Live);
    let store_b = StateStore::new(&root_b, RunMode::Live);
    let planning = PlanPolicy::default();
    let herdr = herdr_with_agent("term-1", AgentStatus::Working, 2, None)?;
    let adapter = github_with_ticket("2026-12-23T10:00:00Z", false)?;

    // Put an event in store_b's spool, but disable session_events in config.
    let e1 = make_record(
        "evt-disabled-1",
        "sess-dis",
        Some("term-1"),
        1,
        "2026-12-23T10:01:00Z",
        SessionEventKind::Start,
        SafeErrorClass::None,
    )?;
    write_record(store_b.paths(), &e1)?;

    let report_a = run_with_config(
        &store_a,
        "2026-12-23T10:02:00Z",
        &herdr,
        &adapter,
        &planning,
        &DisabledWakeupDispatcher,
        SessionEventConfig::default(),
    )?;
    let report_b = run_with_config(
        &store_b,
        "2026-12-23T10:02:00Z",
        &herdr,
        &adapter,
        &planning,
        &DisabledWakeupDispatcher,
        SessionEventConfig {
            enabled: false,
            ..SessionEventConfig::default()
        },
    )?;

    assert_eq!(report_a.session_events, None);
    assert_eq!(report_b.session_events, None);
    assert_eq!(report_a.counters, report_b.counters);
    assert_eq!(report_a.created_decisions, report_b.created_decisions);
    assert_eq!(store_a.load_state()?, store_b.load_state()?);
    // Disabled config must leave spool files untouched and omit session_events from state.json.
    assert!(
        store_b
            .paths()
            .session_events_dir()
            .join("evt-disabled-1.json")
            .exists()
    );
    let raw_state_a = fs::read_to_string(store_a.paths().state_file())?;
    assert!(!raw_state_a.contains("session_events"));

    // Existing sources.json without `session_events` continues to load with defaults.
    let cfg_path = root_a.join("sources.json");
    fs::write(&cfg_path, r#"{"github_repos":["acme/api"]}"#)?;
    let loaded = RunSources::load(&SourceOverrides {
        config: Some(cfg_path),
        ..SourceOverrides::default()
    })?;
    assert_eq!(loaded.session_events, SessionEventConfig::default());

    let _ = fs::remove_dir_all(&root_a);
    let _ = fs::remove_dir_all(&root_b);
    Ok(())
}

#[test]
fn observe_only_policy_records_native_events_without_dispatch_or_wakeups()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("observe-only")?;
    let store = StateStore::new(&root, RunMode::Live);
    let mut planning = PlanPolicy::default();
    planning.repositories.insert(
        RepositoryId::parse("acme/api")?,
        RepositoryRule {
            policy: RepositoryPolicy::Observe,
            user: Some("work-bot".to_owned()),
            active_cap: None,
        },
    );
    let herdr = herdr_with_agent("term-1", AgentStatus::Blocked, 4, None)?;
    let adapter = github_with_ticket("2026-12-23T12:00:00Z", false)?;

    for (id, ts, kind, err) in [
        (
            "o1",
            "2026-12-23T12:00:01Z",
            SessionEventKind::Start,
            SafeErrorClass::None,
        ),
        (
            "o2",
            "2026-12-23T12:00:02Z",
            SessionEventKind::PermissionWait,
            SafeErrorClass::None,
        ),
        (
            "o3",
            "2026-12-23T12:00:03Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        ),
        (
            "o4",
            "2026-12-23T12:00:04Z",
            SessionEventKind::ApiError,
            SafeErrorClass::ProviderOutage,
        ),
        (
            "o5",
            "2026-12-23T12:00:05Z",
            SessionEventKind::Stop,
            SafeErrorClass::None,
        ),
    ] {
        write_record(
            store.paths(),
            &make_record(id, "obs-sess", Some("term-1"), 1, ts, kind, err)?,
        )?;
    }

    let dispatcher = CountingDispatcher::new();
    let report = run_with_config(
        &store,
        "2026-12-23T12:01:00Z",
        &herdr,
        &adapter,
        &planning,
        &dispatcher,
        SessionEventConfig::default(),
    )?;
    assert_eq!(report.session_events.as_ref().map(|r| r.ingested), Some(5));
    assert_eq!(dispatcher.count(), 0);
    assert_eq!(report.counters.wakeups, 0);
    assert!(
        report
            .plan
            .as_ref()
            .is_some_and(|plan| plan.selected().next().is_none())
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}
