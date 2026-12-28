use std::{
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, ConsumptionUnit,
    ExternalId, HerdrId, NonEmptyText, RepositoryId, Ticket, TicketInput, TicketKey, TicketState,
    Timestamp, Tracker,
};
use agent_supervisor_planning::{
    RepositoryPolicy, RepositoryRule, SchedulingMetadata, budget::BudgetPolicy,
    wakeup::WakeupPolicy,
};
use agent_supervisor_process::{
    command::CommandOutput,
    herdr::{ActiveWorktree, HerdrError, HerdrSnapshot, HerdrSource},
    route::{CodexbarRunner, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::{
    loop_detection::{LoopDetectionConfig, LoopWarningKind},
    run::{
        AdapterSource, BlockedConfig, DisabledWakeupDispatcher, RunError, RunPassOptions,
        RunPolicies, RunReport, WakeupBatch, WakeupDispatcher, WakeupOutcome, execute_run_pass,
        preview_pass_with_session_events, run_pass_with_planning,
        sources::{RunSources, SourceOverrides},
    },
};
use agent_supervisor_store::{
    incidents::{FixAssessment, FixScope, PublicationConfig, ValidatedFix},
    session_events::{
        ClaudeHookContext, HookParseOutcome, SessionEventConfig, parse_claude_hook_bytes,
        write_record,
    },
    store::{RunLockAcquisition, RunMode, StatePaths, StateStore},
};
use serde_json::Value;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "supervisor-loop-e2e-{label}-{}-{id}",
            std::process::id()
        ));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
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
    worktrees: Vec<ActiveWorktree>,
}

impl HerdrSource for StubHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Ok((self.snapshot.clone(), self.worktrees.clone()))
    }
}

struct StubAdapter {
    result: AdapterResult,
}

impl AdapterSource for StubAdapter {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.result.clone())
    }
}

struct StubCodexbar;

impl CodexbarRunner for StubCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        let stdout = match provider {
            Provider::Codex => include_str!("../fixtures/codexbar/codex_usage_ok.json"),
            Provider::Antigravity => include_str!("../fixtures/codexbar/antigravity_usage_ok.json"),
            Provider::Cursor => include_str!("../fixtures/codexbar/cursor_usage_ok.json"),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        let stdout = match provider {
            Provider::Codex => include_str!("../fixtures/codexbar/codex_guard_ok.json"),
            Provider::Antigravity => include_str!("../fixtures/codexbar/antigravity_guard_ok.json"),
            Provider::Cursor => include_str!("../fixtures/codexbar/cursor_guard_session_ok.json"),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }
}

struct SpyDispatcher {
    calls: AtomicUsize,
}

impl SpyDispatcher {
    const fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl WakeupDispatcher for SpyDispatcher {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(WakeupOutcome::Skipped)
    }
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn nz(value: u32) -> Result<NonZeroU32, Box<dyn Error>> {
    NonZeroU32::new(value).ok_or_else(|| "expected non-zero u32".into())
}

fn run_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let status = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()?;
    if !status.success() {
        return Err(format!("git {args:?} failed").into());
    }
    Ok(())
}

fn init_worktree_repo(root: &Path, branch: &str) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(root)?;
    run_git(root, &["init", "-b", "main"])?;
    run_git(root, &["config", "user.name", "Test Bot"])?;
    run_git(root, &["config", "user.email", "test@example.com"])?;
    fs::write(root.join("app.txt"), "base\n")?;
    run_git(root, &["add", "app.txt"])?;
    run_git(root, &["commit", "-m", "initial"])?;
    run_git(root, &["checkout", "-b", branch])?;
    Ok(())
}

fn herdr_with_agent(
    terminal: &str,
    workspace: &str,
    status: &str,
    completion_seq: Option<u64>,
    checkout: &Path,
) -> Result<StubHerdr, Box<dyn Error>> {
    let completion_json = completion_seq.map_or_else(|| "null".to_owned(), |seq| seq.to_string());
    let (working, blocked) = match status {
        "working" => (1, 0),
        "blocked" => (0, 1),
        _ => (0, 0),
    };
    let idle = u64::from(status == "idle");
    let done = u64::from(status == "done");
    let snapshot_json = format!(
        r#"{{
            "schema_version": 1,
            "herdr_version": "0.1.0",
            "protocol": 1,
            "counters": {{
                "workspaces": 1, "tabs": 1, "panes": 1, "agents": 1,
                "idle": {idle}, "working": {working}, "blocked": {blocked}, "done": {done}, "unknown": 0
            }},
            "agents": [{{
                "terminal_id": "{terminal}",
                "workspace_id": "{workspace}",
                "tab_id": "t1",
                "pane_id": "p1",
                "agent": "claude",
                "status": "{status}",
                "focused": false,
                "revision": 1,
                "state_change_seq": 1,
                "completion_seq": {completion_json},
                "issue_key": "acme-corp/service#42",
                "repository": "acme-corp/service"
            }}],
            "active_issue_sessions": ["acme-corp/service#42"]
        }}"#
    );
    let snapshot: HerdrSnapshot = serde_json::from_str(&snapshot_json)?;
    let agent_status = match status {
        "working" => AgentStatus::Working,
        "blocked" => AgentStatus::Blocked,
        "idle" => AgentStatus::Idle,
        "done" => AgentStatus::Done,
        _ => AgentStatus::Unknown,
    };
    let worktrees = vec![ActiveWorktree {
        workspace_id: HerdrId::parse(workspace)?,
        checkout_path: checkout.to_path_buf(),
        repo_root: None,
        agent_status,
        repository: Some(RepositoryId::parse("acme-corp/service")?),
        issue_key: Some(TicketKey::parse("acme-corp/service#42")?),
    }];
    Ok(StubHerdr {
        snapshot,
        worktrees,
    })
}

fn github_adapter(at: &str) -> Result<StubAdapter, Box<dyn Error>> {
    let at = ts(at)?;
    let ticket = Ticket::new(TicketInput {
        tracker: Tracker::GithubIssues,
        key: TicketKey::parse("acme-corp/service#42")?,
        id: ExternalId::parse("42")?,
        title: NonEmptyText::parse("Fix loop detection")?,
        state: TicketState::parse("open")?,
        coordinator: None,
        has_open_pull_request: false,
        updated_at: at.clone(),
        comments: Vec::new(),
        scheduling: SchedulingMetadata {
            author: Some("work-bot".to_owned()),
            assignees: vec!["work-bot".to_owned()],
            complete: true,
            ..SchedulingMetadata::default()
        },
    })?;
    let result = AdapterResult::new(AdapterResultInput {
        schema_version: 1,
        adapter: AdapterId::Github,
        collected_at: at,
        pull_requests: Vec::new(),
        tickets: vec![ticket],
        partial_errors: Vec::new(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            1,
            Some(99),
            Some(100),
            None,
        )?,
    })?;
    Ok(StubAdapter { result })
}

fn spool_claude_hook(
    paths: &StatePaths,
    payload: &str,
    terminal: &str,
    attempt: u32,
    at: &str,
) -> Result<(), Box<dyn Error>> {
    let ctx = ClaudeHookContext {
        event_id: None,
        session: None,
        terminal_id: Some(HerdrId::parse(terminal)?),
        attempt: nz(attempt)?,
        now: ts(at)?,
    };
    let HookParseOutcome::Record(record) = parse_claude_hook_bytes(payload.as_bytes(), &ctx)?
    else {
        return Err("expected normalized hook record".into());
    };
    write_record(paths, &record)?;
    Ok(())
}

fn run_bin(args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "binary {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn observe_policies(cfg: LoopDetectionConfig) -> Result<RunPolicies, Box<dyn Error>> {
    let mut policies = RunPolicies {
        loop_detection: Some(cfg),
        ..RunPolicies::default()
    };
    policies.planning.repositories.insert(
        RepositoryId::parse("acme-corp/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Observe,
            user: None,
            active_cap: None,
        },
    );
    Ok(policies)
}

fn run_pass_at(
    store: &StateStore,
    herdr: &StubHerdr,
    dispatcher: &dyn WakeupDispatcher,
    policies: &RunPolicies,
    at: &str,
) -> Result<RunReport, Box<dyn Error>> {
    let adapter = github_adapter(at)?;
    Ok(run_pass_with_planning(
        store,
        ts(at)?,
        herdr,
        &[&adapter],
        &StubCodexbar,
        dispatcher,
        policies,
    )?)
}

fn run_reopened_pass_with_incidents(
    state_root: &Path,
    herdr: &StubHerdr,
    spy: &SpyDispatcher,
    policies: &RunPolicies,
    publication_cfg: &PublicationConfig,
    at: &str,
) -> Result<RunReport, Box<dyn Error>> {
    let store = StateStore::new(state_root, RunMode::Live);
    let adapter = github_adapter(at)?;
    let wakeup = WakeupPolicy::default();
    let budget = BudgetPolicy::default();
    Ok(execute_run_pass(
        &store,
        ts(at)?,
        herdr,
        &[&adapter],
        &StubCodexbar,
        spy,
        RunPassOptions {
            planning: &policies.planning,
            cleanup: None,
            incidents: Some(publication_cfg),
            self_update: None,
            worktree_overlaps: None,
            loop_detection: policies.loop_detection,
            outcome_metrics: None,
            policy: &wakeup,
            blocked_config: BlockedConfig::default(),
            blocked_scope: Some(&policies.blocked_scope),
            budget_policy: Some(&budget),
            session_events: SessionEventConfig::default(),
        },
    )?)
}

#[test]
fn repeated_failures_emit_one_warning_per_episode_and_surface_in_top_and_status()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("failures")?;
    let checkout = tmp.path().join("checkout");
    init_worktree_repo(&checkout, "issue-42-fix")?;
    let state_root = tmp.path().join("state");
    let store = StateStore::new(&state_root, RunMode::Live);
    let policies = observe_policies(LoopDetectionConfig {
        enabled: true,
        repeated_failure_threshold: 3,
        max_history_per_attempt: 4,
        ..LoopDetectionConfig::default()
    })?;
    let spy = SpyDispatcher::new();
    let herdr = herdr_with_agent("term-1", "ws-1", "working", None, &checkout)?;

    for idx in 1..=2 {
        let payload = format!(
            r#"{{"hook_event_name":"PostToolUseFailure","session_id":"sess-42","tool_use_id":"tu-{idx}","error":"timed out"}}"#
        );
        spool_claude_hook(
            store.paths(),
            &payload,
            "term-1",
            1,
            &format!("2026-12-23T10:0{idx}:00Z"),
        )?;
    }
    let r1 = run_pass_at(&store, &herdr, &spy, &policies, "2026-12-23T10:02:00Z")?;
    assert!(
        r1.loop_warnings
            .as_ref()
            .ok_or("missing loop_warnings")?
            .active_warnings
            .is_empty()
    );

    let mut episode_id = String::new();
    for idx in 3..=6 {
        let payload = format!(
            r#"{{"hook_event_name":"PostToolUseFailure","session_id":"sess-42","tool_use_id":"tu-{idx}","error":"timed out"}}"#
        );
        let at = format!("2026-12-23T10:0{idx}:00Z");
        spool_claude_hook(store.paths(), &payload, "term-1", 1, &at)?;
        let report = run_pass_at(&store, &herdr, &spy, &policies, &at)?;
        let lw = report.loop_warnings.as_ref().ok_or("missing report")?;
        assert_eq!(lw.active_warnings.len(), 1);
        assert_eq!(lw.counters.episodes_emitted, 1);
        let warning = lw.active_warnings.first().ok_or("missing warning")?;
        assert_eq!(warning.count, idx);
        assert!(warning.evidence_event_ids.len() <= 4);
        if episode_id.is_empty() {
            episode_id.clone_from(&warning.episode_id);
        } else {
            assert_eq!(warning.episode_id, episode_id);
        }
    }

    assert_eq!(spy.count(), 0);
    let state_dir_str = state_root.to_string_lossy().into_owned();
    let status_out = run_bin(&[
        "status",
        "--json",
        "--state-dir",
        &state_dir_str,
        "--at",
        "2026-12-23T10:07:00Z",
    ])?;
    let status_json: Value = serde_json::from_str(&status_out)?;
    assert_eq!(
        status_json
            .pointer("/loop_warnings/active_warnings/0/kind")
            .and_then(Value::as_str),
        Some("repeated_tool_failure")
    );
    let top_out = run_bin(&[
        "top",
        "--snapshot",
        "--view",
        "attention",
        "--state-dir",
        &state_dir_str,
        "--at",
        "2026-12-23T10:07:00Z",
    ])?;
    assert!(top_out.contains("Loop warning"), "top output:\n{top_out}");
    assert!(top_out.contains("WARNING"), "top output:\n{top_out}");
    assert!(
        top_out.contains("Warning only · observation mode"),
        "top output:\n{top_out}"
    );
    Ok(())
}

#[test]
fn oscillating_abab_diffs_emit_one_warning_and_clear_on_commit_progress()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("oscillating")?;
    let checkout = tmp.path().join("checkout");
    init_worktree_repo(&checkout, "issue-42-fix")?;
    let state_root = tmp.path().join("state");
    let store = StateStore::new(&state_root, RunMode::Live);
    let policies = observe_policies(LoopDetectionConfig {
        enabled: true,
        oscillation_cycles: 2,
        ..LoopDetectionConfig::default()
    })?;
    let herdr = herdr_with_agent("term-1", "ws-1", "working", None, &checkout)?;

    let edits = [
        ("2026-12-23T10:01:00Z", "version A\n", 0usize, 0u64),
        ("2026-12-23T10:02:00Z", "version B\n", 0, 0),
        ("2026-12-23T10:03:00Z", "version A\n", 0, 0),
        ("2026-12-23T10:04:00Z", "version B\n", 1, 1),
        ("2026-12-23T10:05:00Z", "version B\n", 1, 1),
        ("2026-12-23T10:06:00Z", "version A\n", 1, 1),
        ("2026-12-23T10:07:00Z", "version B\n", 1, 1),
    ];
    for (at, content, expected_active, expected_episodes) in edits {
        fs::write(checkout.join("app.txt"), content)?;
        let report = run_pass_at(&store, &herdr, &DisabledWakeupDispatcher, &policies, at)?;
        let lw = report.loop_warnings.as_ref().ok_or("missing report")?;
        assert_eq!(lw.active_warnings.len(), expected_active, "at {at}");
        assert_eq!(lw.counters.episodes_emitted, expected_episodes, "at {at}");
    }

    let state_dir_str = state_root.to_string_lossy().into_owned();
    let top_osc = run_bin(&[
        "top",
        "--snapshot",
        "--view",
        "attention",
        "--state-dir",
        &state_dir_str,
        "--at",
        "2026-12-23T10:07:30Z",
    ])?;
    assert!(
        top_osc.contains("oscillating diff"),
        "top output:\n{top_osc}"
    );

    run_git(&checkout, &["add", "app.txt"])?;
    run_git(&checkout, &["commit", "-m", "commit progress"])?;
    let cleared = run_pass_at(
        &store,
        &herdr,
        &DisabledWakeupDispatcher,
        &policies,
        "2026-12-23T10:08:00Z",
    )?;
    assert!(
        cleared
            .loop_warnings
            .as_ref()
            .ok_or("missing report")?
            .active_warnings
            .is_empty()
    );
    Ok(())
}

#[test]
fn passing_test_loops_normal_waits_and_provider_outages_stay_quiet() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("quiet")?;
    let checkout = tmp.path().join("checkout");
    init_worktree_repo(&checkout, "issue-42-fix")?;
    let state_root = tmp.path().join("state");
    let store = StateStore::new(&state_root, RunMode::Live);
    let policies = observe_policies(LoopDetectionConfig {
        enabled: true,
        repeated_failure_threshold: 2,
        oscillation_cycles: 2,
        ..LoopDetectionConfig::default()
    })?;
    let herdr = herdr_with_agent("term-1", "ws-1", "working", None, &checkout)?;

    for (idx, content) in ["step 1\n", "step 2\n", "step 3\n", "step 3\n", "step 4\n"]
        .into_iter()
        .enumerate()
    {
        let at = format!("2026-12-23T11:0{idx}:00Z");
        fs::write(checkout.join("app.txt"), content)?;
        let report = run_pass_at(&store, &herdr, &DisabledWakeupDispatcher, &policies, &at)?;
        let lw = report.loop_warnings.as_ref().ok_or("missing report")?;
        assert!(lw.active_warnings.is_empty(), "quiet at {at}");
    }

    for (idx, payload) in [
        r#"{"hook_event_name":"StopFailure","session_id":"sess-42","error_type":"provider_outage"}"#,
        r#"{"hook_event_name":"StopFailure","session_id":"sess-42","error_type":"rate_limit"}"#,
        r#"{"hook_event_name":"PostToolUseFailure","session_id":"sess-42","tool_use_id":"o1","error_class":"provider_outage"}"#,
        r#"{"hook_event_name":"PostToolUseFailure","session_id":"sess-42","tool_use_id":"o2","error_class":"rate_limit"}"#,
        r#"{"hook_event_name":"PermissionRequest","session_id":"sess-42"}"#,
    ]
    .into_iter()
    .enumerate()
    {
        spool_claude_hook(
            store.paths(),
            payload,
            "term-1",
            1,
            &format!("2026-12-23T11:1{idx}:00Z"),
        )?;
    }
    let report = run_pass_at(
        &store,
        &herdr,
        &DisabledWakeupDispatcher,
        &policies,
        "2026-12-23T11:15:00Z",
    )?;
    let lw = report.loop_warnings.as_ref().ok_or("missing report")?;
    assert!(lw.active_warnings.is_empty());
    assert_eq!(lw.counters.suppressed_provider_outages, 4);
    assert_eq!(lw.counters.suppressed_normal_waits, 1);
    Ok(())
}

struct SecretCanaries {
    dir: &'static str,
    file: &'static str,
    diff_a: &'static str,
    diff_b: &'static str,
    prompt: &'static str,
    args: &'static str,
    output: &'static str,
}

impl SecretCanaries {
    const fn all(&self) -> [&'static str; 7] {
        [
            self.dir,
            self.file,
            self.diff_a,
            self.diff_b,
            self.prompt,
            self.args,
            self.output,
        ]
    }
}

fn assert_redacted_outputs(
    state_root: &Path,
    canaries: &SecretCanaries,
) -> Result<(), Box<dyn Error>> {
    let store = StateStore::new(state_root, RunMode::Live);
    let state_json = fs::read_to_string(store.paths().state_file())?;
    let obs_json = fs::read_to_string(store.paths().observations_file())?;
    let state_dir_str = state_root.to_string_lossy().into_owned();
    let status_out = run_bin(&[
        "status",
        "--json",
        "--state-dir",
        &state_dir_str,
        "--at",
        "2026-12-23T12:08:00Z",
    ])?;
    let top_out = run_bin(&[
        "top",
        "--snapshot",
        "--view",
        "attention",
        "--state-dir",
        &state_dir_str,
        "--at",
        "2026-12-23T12:08:00Z",
    ])?;

    for (label, blob) in [
        ("state.json", state_json),
        ("observations.json", obs_json),
        ("status --json", status_out),
        ("top --snapshot", top_out),
    ] {
        for canary in canaries.all() {
            assert!(
                !blob.contains(canary),
                "{label} leaked secret `{canary}`:\n{blob}"
            );
        }
    }
    Ok(())
}

fn trusted_loop_policies() -> Result<(RunPolicies, PublicationConfig), Box<dyn Error>> {
    let mut policies = RunPolicies {
        loop_detection: Some(LoopDetectionConfig {
            enabled: true,
            repeated_failure_threshold: 3,
            oscillation_cycles: 2,
            ..LoopDetectionConfig::default()
        }),
        ..RunPolicies::default()
    };
    policies.planning.repositories.insert(
        RepositoryId::parse("acme-corp/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("work-bot".to_owned()),
            active_cap: None,
        },
    );
    let pub_cfg = PublicationConfig {
        target: RepositoryId::parse("acme-corp/harness")?,
        allowed_sources: vec![RepositoryId::parse("acme-corp/service")?],
    };
    Ok((policies, pub_cfg))
}

fn spool_secret_failure(
    paths: &StatePaths,
    canaries: &SecretCanaries,
    idx: u32,
    at: &str,
) -> Result<(), Box<dyn Error>> {
    let payload = format!(
        r#"{{"hook_event_name":"PostToolUseFailure","session_id":"sess-sec","tool_use_id":"tu-s{idx}","prompt":"{}","tool_input":{{"cmd":"{}"}},"command_output":"{}","error":"permission denied: {}","cwd":"/private/{}","transcript_path":"/private/{}/t.jsonl"}}"#,
        canaries.prompt,
        canaries.args,
        canaries.output,
        canaries.output,
        canaries.dir,
        canaries.dir
    );
    spool_claude_hook(paths, &payload, "term-1", 1, at)
}

#[test]
fn warning_never_wakes_or_publishes_and_preserves_redaction_across_restart()
-> Result<(), Box<dyn Error>> {
    let canaries = SecretCanaries {
        dir: "SECRET_CHECKOUT_PATH_TOKEN",
        file: "SECRET_FILENAME_XYZ.txt",
        diff_a: "SECRET_DIFF_BODY_ALPHA_12345",
        diff_b: "SECRET_DIFF_BODY_BETA_67890",
        prompt: "SECRET_PROMPT_LEAK_CANARY",
        args: "SECRET_RAW_ARGS_BEARER_TOKEN",
        output: "SECRET_COMMAND_OUTPUT_PASSWORD",
    };
    let tmp = TempDir::new("redaction-restart")?;
    let checkout = tmp.path().join(canaries.dir);
    init_worktree_repo(&checkout, "issue-42-fix")?;
    let state_root = tmp.path().join("state");
    let (policies, pub_cfg) = trusted_loop_policies()?;
    let spy = SpyDispatcher::new();
    let herdr = herdr_with_agent("term-1", "ws-1", "working", None, &checkout)?;
    let paths = StatePaths::new(&state_root, RunMode::Live);

    fs::write(checkout.join(canaries.file), canaries.diff_a)?;
    for idx in 1..=2 {
        spool_secret_failure(&paths, &canaries, idx, &format!("2026-12-23T12:0{idx}:00Z"))?;
    }
    let before = run_reopened_pass_with_incidents(
        &state_root,
        &herdr,
        &spy,
        &policies,
        &pub_cfg,
        "2026-12-23T12:02:00Z",
    )?;
    assert!(
        before
            .loop_warnings
            .as_ref()
            .ok_or("missing report")?
            .active_warnings
            .is_empty()
    );

    spool_secret_failure(&paths, &canaries, 3, "2026-12-23T12:03:00Z")?;
    let after = run_reopened_pass_with_incidents(
        &state_root,
        &herdr,
        &spy,
        &policies,
        &pub_cfg,
        "2026-12-23T12:03:00Z",
    )?;
    let lw_after = after.loop_warnings.as_ref().ok_or("missing report")?;
    assert_eq!(lw_after.active_warnings.len(), 1);
    let ep_id = lw_after
        .active_warnings
        .first()
        .ok_or("missing warning")?
        .episode_id
        .clone();

    let reobserved = run_reopened_pass_with_incidents(
        &state_root,
        &herdr,
        &spy,
        &policies,
        &pub_cfg,
        "2026-12-23T12:04:00Z",
    )?;
    let lw_re = reobserved.loop_warnings.as_ref().ok_or("missing report")?;
    assert_eq!(lw_re.counters.episodes_emitted, 1);
    assert_eq!(
        lw_re
            .active_warnings
            .first()
            .ok_or("missing warning")?
            .episode_id,
        ep_id
    );

    for (minute, body) in [
        (5, canaries.diff_b),
        (6, canaries.diff_a),
        (7, canaries.diff_b),
    ] {
        fs::write(checkout.join(canaries.file), body)?;
        let _ = run_reopened_pass_with_incidents(
            &state_root,
            &herdr,
            &spy,
            &policies,
            &pub_cfg,
            &format!("2026-12-23T12:0{minute}:00Z"),
        )?;
    }

    assert_eq!(spy.count(), 0);
    let persisted = StateStore::new(&state_root, RunMode::Live)
        .load_state()?
        .ok_or("expected saved state")?;
    assert!(persisted.planning().incidents.incidents.is_empty());
    assert!(persisted.planning().incidents.intents.is_empty());
    assert!(persisted.planning().executions.is_empty());
    assert_redacted_outputs(&state_root, &canaries)?;
    Ok(())
}

fn seed_validated_fix(store: &StateStore) -> Result<(), Box<dyn Error>> {
    let mut state = store.load_state()?.ok_or("missing baseline state")?;
    let fix = ValidatedFix {
        fingerprint: agent_supervisor_store::incidents::fingerprint(
            "agent",
            "agent",
            "Blocked without a qualified observable fact",
        ),
        step: "agent".to_owned(),
        component: "agent".to_owned(),
        source: Some(RepositoryId::parse("acme-corp/service")?),
        repository: RepositoryId::parse("acme-corp/harness")?,
        pull_request: 77,
        merged_at: ts("2026-12-20T10:00:00Z")?,
        merge_commit: "a".repeat(40),
        regression_test: "repro_blocked_loop_regression".to_owned(),
        scope: FixScope::Harness,
        fixed_version: "0.4.0".to_owned(),
    };
    state
        .planning_mut()
        .incidents
        .fixes
        .insert("fix-77".to_owned(), fix);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("unexpected busy lock".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

#[test]
fn confirmed_blockage_reuses_92_and_93_incident_identity_and_fix_memory()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("incident-reuse")?;
    let checkout = tmp.path().join("checkout");
    init_worktree_repo(&checkout, "issue-42-fix")?;
    let state_root = tmp.path().join("state");
    let store = StateStore::new(&state_root, RunMode::Live);
    let policies = observe_policies(LoopDetectionConfig {
        enabled: true,
        repeated_failure_threshold: 2,
        ..LoopDetectionConfig::default()
    })?;

    let working_herdr = herdr_with_agent("term-1", "ws-1", "working", None, &checkout)?;
    let _ = run_pass_at(
        &store,
        &working_herdr,
        &DisabledWakeupDispatcher,
        &policies,
        "2026-12-23T13:00:00Z",
    )?;
    seed_validated_fix(&store)?;

    for idx in 1..=2 {
        let payload = format!(
            r#"{{"hook_event_name":"PostToolUseFailure","session_id":"sess-blk","tool_use_id":"tb-{idx}","error":"tool failed"}}"#
        );
        spool_claude_hook(
            store.paths(),
            &payload,
            "term-1",
            1,
            &format!("2026-12-23T13:0{idx}:00Z"),
        )?;
    }

    let blocked_herdr = herdr_with_agent("term-1", "ws-1", "blocked", None, &checkout)?;
    let report = run_pass_at(
        &store,
        &blocked_herdr,
        &DisabledWakeupDispatcher,
        &policies,
        "2026-12-23T13:02:00Z",
    )?;

    let saved = store.load_state()?.ok_or("missing saved state")?;
    assert_eq!(saved.planning().incidents.incidents.len(), 1);
    let incident = saved
        .planning()
        .incidents
        .incidents
        .values()
        .next()
        .ok_or("missing confirmed incident")?;

    let lw = report
        .loop_warnings
        .as_ref()
        .ok_or("missing loop_warnings")?;
    assert_eq!(lw.active_warnings.len(), 1);
    let warning = lw.active_warnings.first().ok_or("missing warning")?;
    assert_eq!(warning.kind, LoopWarningKind::RepeatedToolFailure);
    let linked = warning
        .confirmed_incident
        .as_ref()
        .ok_or("expected confirmed incident link")?;
    assert_eq!(linked.incident_id, incident.id);
    assert_eq!(linked.fingerprint, incident.fingerprint);
    assert_eq!(linked.history.len(), 1);
    assert_eq!(
        linked.history.first().map(|lead| lead.assessment),
        Some(FixAssessment::SimilarBlockage)
    );

    let state_dir_str = state_root.to_string_lossy().into_owned();
    let top_out = run_bin(&[
        "top",
        "--snapshot",
        "--view",
        "attention",
        "--state-dir",
        &state_dir_str,
        "--at",
        "2026-12-23T13:02:30Z",
    ])?;
    assert!(
        top_out.contains("Warning only · linked incident"),
        "top output:\n{top_out}"
    );
    Ok(())
}

#[test]
fn legacy_config_validation_and_dry_run_preview_remain_compatible() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("compat")?;
    let checkout = tmp.path().join("checkout");
    init_worktree_repo(&checkout, "issue-42-fix")?;
    let state_root = tmp.path().join("state");
    let store = StateStore::new(&state_root, RunMode::Live);

    let legacy_cfg = tmp.path().join("legacy.toml");
    fs::write(
        &legacy_cfg,
        "version = 1\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\n",
    )?;
    let loaded_legacy = RunSources::load(&SourceOverrides {
        config: Some(legacy_cfg),
        ..SourceOverrides::default()
    })?;
    assert!(loaded_legacy.loop_detection.is_none());

    for (idx, bad) in [
        "version = 1\n[contexts.w.repositories.\"a/b\"]\nforge = \"github\"\n[loop_detection]\nenabled = true\nrepeated_failure_threshold = 1\n",
        "version = 1\n[contexts.w.repositories.\"a/b\"]\nforge = \"github\"\n[loop_detection]\nenabled = true\noscillation_cycles = 1\n",
        "version = 1\n[contexts.w.repositories.\"a/b\"]\nforge = \"github\"\n[loop_detection]\nenabled = true\noscillation_cycles = 3\nmax_history_per_attempt = 5\n",
        "version = 1\n[contexts.w.repositories.\"a/b\"]\nforge = \"github\"\n[loop_detection]\nenabled = true\nbogus = true\n",
    ]
    .into_iter()
    .enumerate()
    {
        let path = tmp.path().join(format!("bad-{idx}.toml"));
        fs::write(&path, bad)?;
        assert!(
            RunSources::load(&SourceOverrides {
                config: Some(path),
                ..SourceOverrides::default()
            })
            .is_err(),
            "expected invalid config.toml: {bad}"
        );
    }

    let optin_cfg = tmp.path().join("optin.toml");
    fs::write(
        &optin_cfg,
        r#"version = 1

[loop_detection]
enabled = true
repeated_failure_threshold = 2
oscillation_cycles = 2
max_history_per_attempt = 16
max_tracked_attempts = 16

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;
    let loaded_optin = RunSources::load(&SourceOverrides {
        config: Some(optin_cfg),
        ..SourceOverrides::default()
    })?;
    let policies = RunPolicies {
        planning: loaded_optin.planning,
        loop_detection: loaded_optin.loop_detection,
        ..RunPolicies::default()
    };

    for idx in 1..=2 {
        spool_claude_hook(
            store.paths(),
            &format!(
                r#"{{"hook_event_name":"PostToolUseFailure","session_id":"sess-prev","tool_use_id":"tp-{idx}","error":"timed out"}}"#
            ),
            "term-1",
            1,
            &format!("2026-12-23T14:0{idx}:00Z"),
        )?;
    }

    let herdr = herdr_with_agent("term-1", "ws-1", "working", None, &checkout)?;
    let adapter = github_adapter("2026-12-23T14:02:00Z")?;
    let preview = preview_pass_with_session_events(
        &store,
        ts("2026-12-23T14:02:00Z")?,
        &herdr,
        &[&adapter],
        &StubCodexbar,
        &policies,
        SessionEventConfig::default(),
    )?;
    assert_eq!(
        preview
            .loop_warnings
            .as_ref()
            .ok_or("missing preview loop_warnings")?
            .active_warnings
            .len(),
        1
    );
    assert!(
        !store.paths().state_file().exists(),
        "preview must not write state.json"
    );
    let remaining_spool = fs::read_dir(store.paths().session_events_dir())?.count();
    assert_eq!(remaining_spool, 2, "preview must not delete spool files");
    Ok(())
}
