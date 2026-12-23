use std::{
    cell::Cell,
    error::Error,
    fs,
    io::Write as _,
    num::NonZeroU32,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, ConsumptionUnit,
    ExternalId, HerdrId, NativeEventId, NonEmptyText, RepositoryId, SCHEMA_VERSION,
    SESSION_EVENT_SCHEMA_VERSION, SafeErrorClass, SchedulingMetadata, SessionEventKind,
    SessionEventRecord, SessionEventRecordInput, SessionEventSource, SessionId, Ticket,
    TicketInput, TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_planning::{
    RepositoryPolicy, RepositoryRule, budget::BudgetPolicy, wakeup::WakeupPolicy,
};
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
        RunPassOptions, RunPolicies, WakeupBatch, WakeupDispatcher, WakeupOutcome,
        execute_run_pass, preview_pass_with_session_events,
        sources::{RunSources, SourceOverrides},
    },
};
use agent_supervisor_store::{
    planning::Execution,
    session_events::{ReconciliationStatus, SessionEventConfig, write_record},
    store::{DecisionId, DecisionKind, DecisionRecord, RunMode, StateStore},
};
use serde_json::Value;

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

fn run_events_cli(
    args: &[&str],
    stdin_payload: &[u8],
) -> Result<std::process::Output, Box<dyn Error>> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_payload)?;
    }
    Ok(child.wait_with_output()?)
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
            policy: &wakeup,
            blocked_config: BlockedConfig::default(),
            budget_policy: None,
            session_events,
        },
    )
}

fn seed_active_pr_execution(
    store: &StateStore,
    adapter: &AdapterResult,
    decision_id: &DecisionId,
) -> Result<(), Box<dyn Error>> {
    let mut seeded = store.load_state()?.ok_or("baseline state missing")?;
    let ticket_event = adapter
        .tickets()
        .first()
        .ok_or("expected ticket")?
        .event_id();
    seeded.insert_pending_decision(DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![ticket_event],
        NonEmptyText::parse("Start issue #10")?,
        Timestamp::parse("2026-12-23T10:00:00Z")?,
    )?)?;
    seeded.mark_decision_sent(decision_id, Timestamp::parse("2026-12-23T10:00:00Z")?)?;
    seeded.planning_mut().executions.insert(
        "acme/api#10".to_owned(),
        Execution {
            profile: None,
            decision_id: decision_id.to_string(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term-1".to_owned(),
            before_seq: 1,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
        },
    );
    seeded
        .planning_mut()
        .step_visits
        .insert("acme/api#10:ticket:start".to_owned(), 1);
    let agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) =
        store.try_acquire_run_lock()?
    else {
        return Err("expected lock".into());
    };
    lock.save_state(&seeded)?;
    lock.release()?;
    Ok(())
}

fn ingest_five_claude_hooks(state_dir_str: &str) -> Result<(), Box<dyn Error>> {
    let hooks = [
        (
            "2026-12-23T10:01:00Z",
            r#"{"hook_event_name":"SessionStart","session_id":"claude-s1"}"#,
        ),
        (
            "2026-12-23T10:02:00Z",
            r#"{"hook_event_name":"PermissionRequest","session_id":"claude-s1","tool_name":"Bash","tool_input":{"command":"git push --force"}}"#,
        ),
        (
            "2026-12-23T10:03:00Z",
            r#"{"hook_event_name":"PostToolUseFailure","session_id":"claude-s1","tool_name":"Bash","error":"command timed out"}"#,
        ),
        (
            "2026-12-23T10:04:00Z",
            r#"{"hook_event_name":"StopFailure","session_id":"claude-s1","error_type":"rate_limit"}"#,
        ),
        (
            "2026-12-23T10:05:00Z",
            r#"{"hook_event_name":"Stop","session_id":"claude-s1"}"#,
        ),
    ];

    for (at, payload) in hooks {
        let output = run_events_cli(
            &[
                "events",
                "ingest",
                "--source",
                "claude-hook",
                "--state-dir",
                state_dir_str,
                "--terminal-id",
                "term-1",
                "--attempt",
                "1",
                "--at",
                at,
                "--json",
            ],
            payload.as_bytes(),
        )?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout)?;
        assert!(!stdout.contains("permissionDecision"));
        assert!(!stdout.contains("git push --force"));
    }
    Ok(())
}

fn assert_five_event_reconciliation(
    summary: &agent_supervisor_runtime::run::SessionEventsPassReport,
    store: &StateStore,
    decision_id: &DecisionId,
    dispatcher: &CountingDispatcher,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(
        (
            summary.ingested,
            summary.duplicate,
            summary.late,
            summary.stale_attempt,
            summary.malformed
        ),
        (5, 0, 0, 0, 0)
    );
    let kinds: Vec<SessionEventKind> = summary.reconciled.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        vec![
            SessionEventKind::Start,
            SessionEventKind::PermissionWait,
            SessionEventKind::ToolFailure,
            SessionEventKind::ApiError,
            SessionEventKind::Stop,
        ]
    );
    let reconciliations: Vec<ReconciliationStatus> = summary
        .reconciled
        .iter()
        .map(|e| e.reconciliation)
        .collect();
    assert_eq!(
        reconciliations,
        vec![
            ReconciliationStatus::Corroborated,
            ReconciliationStatus::AwaitingAuthoritativeConfirmation,
            ReconciliationStatus::Observed,
            ReconciliationStatus::Observed,
            ReconciliationStatus::AwaitingAuthoritativeConfirmation,
        ]
    );
    let persisted = store.load_state()?.ok_or("state missing")?;
    assert!(persisted.planning().step_results.is_empty());
    assert!(persisted.planning().executions.contains_key("acme/api#10"));
    assert!(persisted.active_decision(decision_id).is_some());
    assert_eq!(dispatcher.count(), 0);
    let obs = persisted
        .planning()
        .session_events
        .sessions
        .get(&SessionId::parse("claude-s1")?)
        .ok_or("missing session observation")?;
    assert_eq!(
        (
            obs.starts,
            obs.permission_waits,
            obs.tool_failures,
            obs.api_errors,
            obs.stops
        ),
        (1, 1, 1, 1, 1)
    );
    assert_eq!(obs.authoritative_pr_present, Some(false));
    assert_eq!(
        obs.reconciliation,
        ReconciliationStatus::AwaitingAuthoritativeConfirmation
    );
    Ok(())
}

#[test]
fn replays_all_five_event_kinds_and_keeps_herdr_and_forge_authoritative()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("replay-five")?;
    let store = StateStore::new(&root, RunMode::Live);
    let planning = PlanPolicy::default();
    let herdr_working = herdr_with_agent("term-1", AgentStatus::Working, 2, None)?;
    let adapter_no_pr = github_with_ticket("2026-12-23T10:00:00Z", false)?;

    run_with_config(
        &store,
        "2026-12-23T10:00:00Z",
        &herdr_working,
        &adapter_no_pr,
        &planning,
        &DisabledWakeupDispatcher,
        SessionEventConfig::default(),
    )?;
    let decision_id = DecisionId::parse("dec-pr-step-1")?;
    seed_active_pr_execution(&store, &adapter_no_pr, &decision_id)?;

    let state_dir_str = root.to_string_lossy().into_owned();
    ingest_five_claude_hooks(&state_dir_str)?;

    let dispatcher = CountingDispatcher::new();
    let report = run_with_config(
        &store,
        "2026-12-23T10:06:00Z",
        &herdr_working,
        &adapter_no_pr,
        &planning,
        &dispatcher,
        SessionEventConfig::default(),
    )?;
    let summary = report
        .session_events
        .as_ref()
        .ok_or("expected session_events report")?;
    assert_five_event_reconciliation(summary, &store, &decision_id, &dispatcher)?;

    let herdr_done = herdr_with_agent("term-1", AgentStatus::Done, 3, Some(1))?;
    run_with_config(
        &store,
        "2026-12-23T10:07:00Z",
        &herdr_done,
        &adapter_no_pr,
        &planning,
        &dispatcher,
        SessionEventConfig::default(),
    )?;
    let persisted_done = store.load_state()?.ok_or("state missing")?;
    assert!(persisted_done.planning().step_results.is_empty());
    let obs_done = persisted_done
        .planning()
        .session_events
        .sessions
        .get(&SessionId::parse("claude-s1")?)
        .ok_or("missing session observation")?;
    assert_eq!(obs_done.herdr_status, Some(AgentStatus::Done));
    assert_eq!(
        obs_done.reconciliation,
        ReconciliationStatus::AwaitingAuthoritativeConfirmation
    );

    let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--json",
            "--state-dir",
            &state_dir_str,
            "--at",
            "2026-12-23T10:08:00Z",
        ])
        .output()?;
    assert!(status_out.status.success());
    let status_json: Value = serde_json::from_slice(&status_out.stdout)?;
    assert_eq!(
        status_json
            .pointer("/session_events/counters/accepted")
            .and_then(Value::as_u64),
        Some(5)
    );
    assert_eq!(
        status_json
            .pointer("/session_events/sessions/claude-s1/stops")
            .and_then(Value::as_u64),
        Some(1)
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn seed_rejected_spool_batch(
    paths: &agent_supervisor_store::store::StatePaths,
    outside: &Path,
    duplicate: &SessionEventRecord,
) -> Result<(), Box<dyn Error>> {
    write_record(paths, duplicate)?;
    write_record(
        paths,
        &make_record(
            "evt-late-a2",
            "sess-1",
            Some("term-1"),
            2,
            "2026-12-23T10:11:00Z",
            SessionEventKind::PermissionWait,
            SafeErrorClass::None,
        )?,
    )?;
    write_record(
        paths,
        &make_record(
            "evt-stale-a1",
            "sess-1",
            Some("term-1"),
            1,
            "2026-12-23T10:15:00Z",
            SessionEventKind::Stop,
            SafeErrorClass::None,
        )?,
    )?;
    let spool = paths.session_events_dir();
    fs::write(spool.join("bad-json.json"), b"{broken")?;
    fs::write(
        spool.join("bad-unknown-field.json"),
        br#"{"schema_version":1,"event_id":"x","source":"claude_code","session":"sess-1","attempt":2,"timestamp":"2026-12-23T10:16:00Z","kind":"start","error_class":"none","prompt":"forbidden"}"#,
    )?;
    fs::write(spool.join("bad-oversized.json"), vec![b' '; 4096])?;
    fs::write(outside, serde_json::to_vec(duplicate)?)?;
    symlink(outside, spool.join("bad-symlink.json"))?;
    Ok(())
}

#[test]
fn duplicate_late_malformed_and_stale_attempt_events_cannot_repeat_actions()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("dedup-stale-malformed")?;
    let store = StateStore::new(&root, RunMode::Live);
    let planning = PlanPolicy::default();
    let herdr = herdr_with_agent("term-1", AgentStatus::Working, 2, None)?;
    let adapter = github_with_ticket("2026-12-23T10:00:00Z", false)?;

    let e_start = make_record(
        "evt-start-a2",
        "sess-1",
        Some("term-1"),
        2,
        "2026-12-23T10:10:00Z",
        SessionEventKind::Start,
        SafeErrorClass::None,
    )?;
    let e_fail = make_record(
        "evt-fail-a2",
        "sess-1",
        Some("term-1"),
        2,
        "2026-12-23T10:12:00Z",
        SessionEventKind::ToolFailure,
        SafeErrorClass::ToolExecutionFailed,
    )?;
    write_record(store.paths(), &e_start)?;
    write_record(store.paths(), &e_fail)?;

    let dispatcher = CountingDispatcher::new();
    let pass1 = run_with_config(
        &store,
        "2026-12-23T10:13:00Z",
        &herdr,
        &adapter,
        &planning,
        &dispatcher,
        SessionEventConfig::default(),
    )?;
    assert_eq!(pass1.session_events.as_ref().map(|r| r.ingested), Some(2));

    let outside = root.join("outside.json");
    seed_rejected_spool_batch(store.paths(), &outside, &e_start)?;

    let pass2 = run_with_config(
        &store,
        "2026-12-23T10:16:00Z",
        &herdr,
        &adapter,
        &planning,
        &dispatcher,
        SessionEventConfig::default(),
    )?;
    let summary = pass2
        .session_events
        .as_ref()
        .ok_or("expected session_events summary")?;
    assert_eq!(
        (
            summary.ingested,
            summary.duplicate,
            summary.late,
            summary.stale_attempt,
            summary.malformed
        ),
        (0, 1, 1, 1, 4)
    );
    assert_eq!(dispatcher.count(), 0);
    assert!(outside.exists());

    let state = store.load_state()?.ok_or("state missing")?;
    let obs = state
        .planning()
        .session_events
        .sessions
        .get(&SessionId::parse("sess-1")?)
        .ok_or("missing session")?;
    assert_eq!(
        (
            obs.current_attempt.get(),
            obs.last_kind,
            obs.starts,
            obs.tool_failures,
            obs.permission_waits,
            obs.stops
        ),
        (2, SessionEventKind::ToolFailure, 1, 1, 0, 0)
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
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
fn bounded_retention_evicts_old_entries_and_blocks_evicted_replay() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("retention")?;
    let store = StateStore::new(&root, RunMode::Live);
    let planning = PlanPolicy::default();
    let herdr = herdr_with_agent("term-1", AgentStatus::Working, 2, None)?;
    let adapter = github_with_ticket("2026-12-23T10:00:00Z", false)?;
    let config = SessionEventConfig {
        enabled: true,
        max_retained_events: 2,
        max_seen_ids: 3,
        max_sessions: 2,
        max_age_secs: 600,
    };

    for (id, sess, ts) in [
        ("evt-1", "s1", "2026-12-23T10:01:00Z"),
        ("evt-2", "s2", "2026-12-23T10:02:00Z"),
        ("evt-3", "s3", "2026-12-23T10:03:00Z"),
        ("evt-4", "s4", "2026-12-23T10:04:00Z"),
        ("evt-5", "s5", "2026-12-23T10:05:00Z"),
    ] {
        write_record(
            store.paths(),
            &make_record(
                id,
                sess,
                Some("term-1"),
                1,
                ts,
                SessionEventKind::Start,
                SafeErrorClass::None,
            )?,
        )?;
    }

    let report = run_with_config(
        &store,
        "2026-12-23T10:06:00Z",
        &herdr,
        &adapter,
        &planning,
        &DisabledWakeupDispatcher,
        config,
    )?;
    assert!(
        report
            .session_events
            .as_ref()
            .is_some_and(|r| r.evicted > 0)
    );

    let state = store.load_state()?.ok_or("state missing")?;
    let se = &state.planning().session_events;
    assert_eq!(se.recent_events.len(), 2);
    assert_eq!(se.seen_ids.len(), 3);
    assert_eq!(se.sessions.len(), 2);
    assert_eq!(
        se.retention_watermark,
        Some(Timestamp::parse("2026-12-23T10:02:00Z")?)
    );

    // Replaying evicted evt-1 must be classified as late and never repeat actions.
    write_record(
        store.paths(),
        &make_record(
            "evt-1",
            "s1",
            Some("term-1"),
            1,
            "2026-12-23T10:01:00Z",
            SessionEventKind::Start,
            SafeErrorClass::None,
        )?,
    )?;
    let replay = run_with_config(
        &store,
        "2026-12-23T10:07:00Z",
        &herdr,
        &adapter,
        &planning,
        &DisabledWakeupDispatcher,
        config,
    )?;
    let summary = replay.session_events.as_ref().ok_or("expected summary")?;
    assert_eq!(summary.ingested, 0);
    assert_eq!(summary.late, 1);

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn assert_no_hostile_secrets(text: &str) {
    for secret in [
        "TOP_SECRET_USER_PROMPT",
        "TOP_SECRET_ARG_TOKEN",
        "TOP_SECRET_TOOL_INPUT",
        "TOP_SECRET_STDOUT_OUTPUT",
        "TOP_SECRET_TOOL_RESPONSE",
        "TOP_SECRET_ERROR_PATH",
    ] {
        assert!(!text.contains(secret), "leaked `{secret}` in `{text}`");
    }
}

fn ingest_hostile_hook(
    state_dir: &str,
    dry_run: bool,
    hostile: &[u8],
) -> Result<std::process::Output, Box<dyn Error>> {
    let mut args = vec![
        "events",
        "ingest",
        "--source",
        "claude-hook",
        "--state-dir",
        state_dir,
        "--terminal-id",
        "term-1",
        "--at",
        "2026-12-23T11:00:00Z",
        "--json",
    ];
    if dry_run {
        args.push("--dry-run");
    }
    run_events_cli(&args, hostile)
}

#[test]
fn redaction_before_persistence_and_read_only_dry_run_leave_disk_clean()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("redaction-dry-run")?;
    let state_dir_str = root.to_string_lossy().into_owned();
    let hostile = br#"{
        "hook_event_name": "PostToolUseFailure",
        "session_id": "claude-redacted",
        "prompt": "TOP_SECRET_USER_PROMPT",
        "arguments": "--token=TOP_SECRET_ARG_TOKEN",
        "tool_input": {"command": "cat /etc/shadow # TOP_SECRET_TOOL_INPUT"},
        "command_output": "TOP_SECRET_STDOUT_OUTPUT",
        "tool_response": "TOP_SECRET_TOOL_RESPONSE",
        "error": "permission denied reading TOP_SECRET_ERROR_PATH"
    }"#;

    let dry_out = ingest_hostile_hook(&state_dir_str, true, hostile)?;
    assert_eq!(dry_out.status.code(), Some(0));
    let dry_stdout = String::from_utf8(dry_out.stdout)?;
    let dry_stderr = String::from_utf8(dry_out.stderr)?;
    assert!(dry_stderr.is_empty());
    assert!(dry_stdout.contains("\"dry_run\":true"));
    assert!(dry_stdout.contains("\"permission_denied\""));
    assert!(!root.join("session-events").exists());
    assert_no_hostile_secrets(&dry_stdout);
    assert_no_hostile_secrets(&dry_stderr);

    let live_out = ingest_hostile_hook(&state_dir_str, false, hostile)?;
    assert_eq!(live_out.status.code(), Some(0));

    let spool_files: Vec<PathBuf> = fs::read_dir(root.join("session-events"))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert_eq!(spool_files.len(), 1);
    let spool_file = spool_files.first().ok_or("expected file")?;
    assert_no_hostile_secrets(&fs::read_to_string(spool_file)?);

    let store = StateStore::new(&root, RunMode::Live);
    let herdr = StaticHerdr(herdr_with_agent("term-1", AgentStatus::Working, 2, None)?);
    let adapter = StaticAdapter(github_with_ticket("2026-12-23T11:00:00Z", false)?);
    let adapters: [&dyn AdapterSource; 1] = [&adapter];
    let policies = RunPolicies {
        planning: PlanPolicy::default(),
        wakeup: WakeupPolicy::default(),
        budget: BudgetPolicy::default(),
        blocked: BlockedConfig::default(),
        worktree_overlaps: None,
    };

    let preview = preview_pass_with_session_events(
        &store,
        Timestamp::parse("2026-12-23T11:01:00Z")?,
        &herdr,
        &adapters,
        &StaticCodexbar,
        &policies,
        SessionEventConfig::default(),
    )?;
    assert!(preview.preview);
    assert_eq!(preview.session_events.as_ref().map(|r| r.ingested), Some(1));
    assert!(!store.paths().state_file().exists());
    assert!(spool_file.exists());

    let live_report = run_with_config(
        &store,
        "2026-12-23T11:02:00Z",
        &herdr.0,
        &adapter.0,
        &PlanPolicy::default(),
        &DisabledWakeupDispatcher,
        SessionEventConfig::default(),
    )?;
    assert_eq!(
        live_report.session_events.as_ref().map(|r| r.ingested),
        Some(1)
    );
    assert!(!spool_file.exists());
    assert_no_secrets_under(&root)?;

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn assert_no_secrets_under(dir: &Path) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            assert_no_secrets_under(&path)?;
        } else if path.is_file() {
            let content = fs::read_to_string(&path).unwrap_or_default();
            assert!(
                !content.contains("TOP_SECRET_"),
                "leaked secret in {}",
                path.display()
            );
        }
    }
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
