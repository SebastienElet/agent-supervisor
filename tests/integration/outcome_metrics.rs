use std::{
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption,
    CiConclusion, CiRun, CiStatus, CommitSha, ConsumptionUnit, ExternalId, Forge, HerdrId,
    NativeEventId, NonEmptyText, PullRequest, PullRequestInput, PullRequestNumber,
    PullRequestState, ReportedTokenUsage, RepositoryId, Review, ReviewDecision, SCHEMA_VERSION,
    SESSION_EVENT_SCHEMA_VERSION, SafeErrorClass, SchedulingMetadata, SessionEventKind,
    SessionEventRecord, SessionEventRecordInput, SessionEventSource, SessionId, Ticket,
    TicketInput, TicketKey, TicketState, Timestamp, Tracker,
    profile::{Harness, Profile, ResolvedProfile},
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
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
        AdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies,
        preview_pass_with_session_events, run_pass_with_sources,
        sources::{RunSources, SourceOverrides},
    },
};
use agent_supervisor_store::{
    cleanup::{CleanupRecord, Target as CleanupTarget},
    outcome_metrics::OutcomeMetricsConfig,
    planning::Execution,
    session_events::{SessionEventConfig, write_record},
    store::{RunLockAcquisition, RunMode, StateStore},
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

fn temp_dir(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "supervisor-outcome-metrics-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root)?;
    Ok(root)
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn nz32(value: u32) -> Result<NonZeroU32, Box<dyn Error>> {
    NonZeroU32::new(value).ok_or_else(|| "expected non-zero u32".into())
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
        Ok(CommandOutput {
            stdout: r#"{"usage":{"primary":{"usedPercent":15.0}}}"#.to_owned(),
            stderr: String::new(),
            exit_code: Some(0),
        })
    }

    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            stdout: r#"{"usage":{"primary":{"usedPercent":15.0}}}"#.to_owned(),
            stderr: String::new(),
            exit_code: Some(0),
        })
    }
}

fn repo() -> Result<RepositoryId, Box<dyn Error>> {
    Ok(RepositoryId::parse("acme-corp/service")?)
}

fn profile(name: &str, harness: Harness, model: &str, pool: &str) -> ResolvedProfile {
    ResolvedProfile {
        name: name.to_owned(),
        origin: "global.workflow".to_owned(),
        definition: Profile {
            harness,
            model: Some(model.to_owned()),
            provider_pool: pool.to_owned(),
            settings: None,
        },
    }
}

fn make_ticket(
    number: u64,
    label: &str,
    linked_pr: Option<u64>,
    state: &str,
    at: &str,
) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        scheduling: SchedulingMetadata {
            labels: vec![label.to_owned()],
            linked_pull_requests: linked_pr
                .map(|pr| format!("acme-corp/service#{pr}"))
                .into_iter()
                .collect(),
            complete: true,
            ..SchedulingMetadata::default()
        },
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(format!("issue-{number}"))?,
        key: TicketKey::parse(format!("acme-corp/service#{number}"))?,
        title: NonEmptyText::parse(format!("Task {number}"))?,
        state: TicketState::parse(state)?,
        updated_at: ts(at)?,
        coordinator: None,
        has_open_pull_request: linked_pr.is_some(),
        comments: Vec::new(),
    })?)
}

fn make_pr(
    number: u64,
    state: PullRequestState,
    head_sha: &str,
    ci: Option<(u32, CiConclusion)>,
    reviewer: Option<(&str, &str)>,
    at: &str,
) -> Result<PullRequest, Box<dyn Error>> {
    let ci_runs = match ci {
        Some((attempt, conclusion)) => vec![CiRun::new(
            ExternalId::parse(format!("ci-{number}-{attempt}"))?,
            NonEmptyText::parse("ci")?,
            attempt,
            CiStatus::Completed,
            Some(conclusion),
            Some(ts(at)?),
        )?],
        None => Vec::new(),
    };
    let reviews = match reviewer {
        Some((id, author)) => vec![Review::new(
            ExternalId::parse(id)?,
            ActorId::parse(author)?,
            ReviewDecision::Approved,
            Some(ts(at)?),
        )?],
        None => Vec::new(),
    };
    Ok(PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: repo()?,
        number: PullRequestNumber::new(number)?,
        title: NonEmptyText::parse(format!("PR {number}"))?,
        source_branch: None,
        destination_branch: None,
        state,
        is_draft: false,
        head_sha: CommitSha::parse(head_sha)?,
        author: ActorId::parse("work-bot")?,
        updated_at: ts(at)?,
        ci_runs,
        reviews,
        requested_reviewers: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?)
}

fn make_adapter(
    tickets: Vec<Ticket>,
    pull_requests: Vec<PullRequest>,
    at: &str,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: ts(at)?,
        pull_requests,
        tickets,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            1,
            Some(4999),
            Some(5000),
            None,
        )?,
        partial_errors: Vec::new(),
    })?)
}

fn make_agent(
    terminal: &str,
    issue: &str,
    status: AgentStatus,
    completion_seq: Option<u64>,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal)?,
        workspace_id: HerdrId::parse(format!("ws-{terminal}"))?,
        tab_id: HerdrId::parse(format!("tab-{terminal}"))?,
        pane_id: HerdrId::parse(format!("pane-{terminal}"))?,
        agent: Some(NonEmptyText::parse("claude")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq: 2,
        completion_seq,
        issue_key: Some(TicketKey::parse(issue)?),
        repository: Some(repo()?),
    }))
}

fn make_herdr(agents: Vec<AgentSnapshot>) -> Result<HerdrSnapshot, Box<dyn Error>> {
    let count = u64::try_from(agents.len())?;
    let active_issue_sessions: Vec<TicketKey> = agents
        .iter()
        .filter_map(|agent| agent.issue_key().cloned())
        .collect();
    let working = u64::try_from(
        agents
            .iter()
            .filter(|a| a.status() == AgentStatus::Working)
            .count(),
    )?;
    let done = u64::try_from(
        agents
            .iter()
            .filter(|a| a.status() == AgentStatus::Done)
            .count(),
    )?;
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.0")?,
        protocol: nz32(1)?,
        counters: SnapshotCounters {
            workspaces: count,
            tabs: count,
            panes: count,
            agents: count,
            idle: 0,
            working,
            blocked: 0,
            done,
            unknown: 0,
        },
        agents,
        active_issue_sessions,
    })?)
}

fn seed_execution(
    store: &StateStore,
    work_id: &str,
    decision_id: &str,
    step: &str,
    visits: u32,
    terminal_id: &str,
    resolved: ResolvedProfile,
) -> TestResult {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = store.load_state()?.ok_or("missing state")?;
    state
        .planning_mut()
        .profiled_work
        .insert(work_id.to_owned());
    state
        .planning_mut()
        .step_visits
        .insert(format!("{work_id}:ticket:{step}"), visits);
    state.planning_mut().executions.insert(
        work_id.to_owned(),
        Execution {
            profile: Some(resolved),
            decision_id: decision_id.to_owned(),
            workflow: "ticket".to_owned(),
            step: step.to_owned(),
            terminal_id: terminal_id.to_owned(),
            before_seq: 1,
            before_completion: Some(1),
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

fn seed_cleanup_merge(store: &StateStore, pr_number: u64, sha: &str) -> TestResult {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = store.load_state()?.ok_or("missing state")?;
    state.cleanups_mut().push(CleanupRecord {
        repository: repo()?,
        number: PullRequestNumber::new(pr_number)?,
        target: Some(CleanupTarget {
            root: PathBuf::from("/tmp/repo"),
            remote: "origin".to_owned(),
            checkout: PathBuf::from("/tmp/wt"),
            workspace: "ws-1".to_owned(),
            branch: "issue-1-workflow".to_owned(),
            head: CommitSha::parse(sha)?,
            merge: CommitSha::parse(sha)?,
        }),
        complete: true,
        events: Vec::new(),
    });
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

fn observe_only_policy() -> Result<PlanPolicy, Box<dyn Error>> {
    let mut planning = PlanPolicy::default();
    planning.repositories.insert(
        repo()?,
        RepositoryRule {
            policy: RepositoryPolicy::Observe,
            user: Some("work-bot".to_owned()),
            active_cap: None,
        },
    );
    Ok(planning)
}

fn run_cli_command(state_dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(args)
        .arg("--state-dir")
        .arg(state_dir)
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn assert_sources_opt_in_parsing(root: &Path) -> TestResult {
    let legacy_path = root.join("legacy-config.toml");
    fs::write(
        &legacy_path,
        "version = 1\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\n",
    )?;
    let legacy = RunSources::load(&SourceOverrides {
        config: Some(legacy_path),
        ..SourceOverrides::default()
    })?;
    assert!(legacy.outcome_metrics.is_none());

    let optin_path = root.join("optin-config.toml");
    fs::write(
        &optin_path,
        r#"version = 1

[outcome_metrics]
enabled = true
window_secs = 86400

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;
    let optin = RunSources::load(&SourceOverrides {
        config: Some(optin_path),
        ..SourceOverrides::default()
    })?;
    assert!(optin.outcome_metrics.is_some_and(|cfg| cfg.enabled));
    Ok(())
}

#[test]
fn opt_in_config_preserves_existing_sources_observe_policy_and_routing() -> TestResult {
    let root = temp_dir("optin-compat")?;
    assert_sources_opt_in_parsing(&root)?;

    let store_off = StateStore::new(root.join("state-off"), RunMode::Live);
    let store_on = StateStore::new(root.join("state-on"), RunMode::Live);
    let adapter = StaticAdapter(make_adapter(
        vec![make_ticket(
            1,
            "bug",
            Some(101),
            "open",
            "2026-12-23T10:00:00Z",
        )?],
        vec![make_pr(
            101,
            PullRequestState::Open,
            "1111111111111111111111111111111111111111",
            Some((1, CiConclusion::Success)),
            None,
            "2026-12-23T10:00:00Z",
        )?],
        "2026-12-23T10:00:00Z",
    )?);
    let herdr = StaticHerdr(make_herdr(Vec::new())?);
    let planning = observe_only_policy()?;

    let off_policies = RunPolicies {
        planning: planning.clone(),
        ..RunPolicies::default()
    };
    let on_policies = RunPolicies {
        planning,
        outcome_metrics: Some(OutcomeMetricsConfig {
            enabled: true,
            ..OutcomeMetricsConfig::default()
        }),
        ..RunPolicies::default()
    };

    let rep_off = run_pass_with_sources(
        &store_off,
        ts("2026-12-23T10:00:00Z")?,
        &herdr,
        &[&adapter],
        &StaticCodexbar,
        &DisabledWakeupDispatcher,
        &off_policies,
    )?;
    let rep_on = run_pass_with_sources(
        &store_on,
        ts("2026-12-23T10:00:00Z")?,
        &herdr,
        &[&adapter],
        &StaticCodexbar,
        &DisabledWakeupDispatcher,
        &on_policies,
    )?;

    assert_eq!(rep_off.route, rep_on.route);
    assert_eq!(rep_off.plan, rep_on.plan);
    assert_eq!(rep_off.counters.wakeups, 0);
    assert_eq!(rep_on.counters.wakeups, 0);
    assert!(rep_off.outcome_metrics.is_none());
    assert!(rep_on.outcome_metrics.is_some());

    let state_off_json = fs::read_to_string(store_off.paths().state_file())?;
    assert!(!state_off_json.contains("outcome_metrics"));

    let status_off: Value = serde_json::from_str(&run_cli_command(
        &root.join("state-off"),
        &["status", "--json"],
    )?)?;
    assert_eq!(
        status_off.pointer("/metrics/autonomous_outcomes/enabled"),
        Some(&json!(false))
    );

    let state_before_preview = fs::read(store_on.paths().state_file())?;
    let preview = preview_pass_with_session_events(
        &store_on,
        ts("2026-12-23T10:05:00Z")?,
        &herdr,
        &[&adapter],
        &StaticCodexbar,
        &on_policies,
        SessionEventConfig::default(),
    )?;
    assert!(preview.outcome_metrics.is_some());
    assert_eq!(
        fs::read(store_on.paths().state_file())?,
        state_before_preview
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn phase1_adapter() -> Result<AdapterResult, Box<dyn Error>> {
    make_adapter(
        vec![
            make_ticket(1, "bug", Some(101), "open", "2026-12-23T10:00:00Z")?,
            make_ticket(2, "bug", Some(102), "open", "2026-12-23T10:00:00Z")?,
            make_ticket(3, "bug", Some(103), "open", "2026-12-23T10:00:00Z")?,
            make_ticket(4, "bug", Some(104), "open", "2026-12-23T10:00:00Z")?,
            make_ticket(5, "bug", Some(105), "open", "2026-12-23T10:00:00Z")?,
            make_ticket(6, "feature", None, "open", "2026-12-23T10:00:00Z")?,
        ],
        vec![
            make_pr(
                101,
                PullRequestState::Open,
                "1111111111111111111111111111111111111111",
                Some((1, CiConclusion::Success)),
                None,
                "2026-12-23T10:00:00Z",
            )?,
            make_pr(
                102,
                PullRequestState::Open,
                "2222222222222222222222222222222222222222",
                Some((1, CiConclusion::Failure)),
                None,
                "2026-12-23T10:00:00Z",
            )?,
            make_pr(
                103,
                PullRequestState::Open,
                "3333333333333333333333333333333333333333",
                Some((1, CiConclusion::Success)),
                Some(("rev-human-1", "alice-reviewer")),
                "2026-12-23T10:00:00Z",
            )?,
            make_pr(
                104,
                PullRequestState::Open,
                "4444444444444444444444444444444444444444",
                Some((1, CiConclusion::Failure)),
                None,
                "2026-12-23T10:00:00Z",
            )?,
            make_pr(
                105,
                PullRequestState::Open,
                "5555555555555555555555555555555555555555",
                None,
                None,
                "2026-12-23T10:00:00Z",
            )?,
        ],
        "2026-12-23T10:00:00Z",
    )
}

fn phase3_adapter() -> Result<AdapterResult, Box<dyn Error>> {
    make_adapter(
        vec![make_ticket(
            6,
            "feature",
            None,
            "open",
            "2026-12-23T10:12:00Z",
        )?],
        vec![
            make_pr(
                101,
                PullRequestState::Merged,
                "1111111111111111111111111111111111111111",
                Some((1, CiConclusion::Success)),
                None,
                "2026-12-23T10:12:00Z",
            )?,
            make_pr(
                102,
                PullRequestState::Merged,
                "222222222222222222222222222222222222222b",
                Some((1, CiConclusion::Success)),
                None,
                "2026-12-23T10:12:00Z",
            )?,
            make_pr(
                103,
                PullRequestState::Merged,
                "3333333333333333333333333333333333333333",
                Some((1, CiConclusion::Success)),
                Some(("rev-human-1", "alice-reviewer")),
                "2026-12-23T10:12:00Z",
            )?,
            make_pr(
                104,
                PullRequestState::Merged,
                "444444444444444444444444444444444444444b",
                Some((1, CiConclusion::Success)),
                None,
                "2026-12-23T10:12:00Z",
            )?,
            make_pr(
                105,
                PullRequestState::Closed,
                "5555555555555555555555555555555555555555",
                None,
                None,
                "2026-12-23T10:12:00Z",
            )?,
        ],
        "2026-12-23T10:12:00Z",
    )
}

fn seed_initial_executions_and_usage(
    store: &StateStore,
    qwen: &ResolvedProfile,
    codex: &ResolvedProfile,
) -> TestResult {
    for (work, dec, term, prof) in [
        ("acme-corp/service#1", "dec-1", "term-1", qwen.clone()),
        ("acme-corp/service#2", "dec-2", "term-2", qwen.clone()),
        ("acme-corp/service#3", "dec-3", "term-3", codex.clone()),
        ("acme-corp/service#4", "dec-4", "term-4", qwen.clone()),
        ("acme-corp/service#5", "dec-5", "term-5", codex.clone()),
        ("acme-corp/service#6", "dec-6", "term-6", qwen.clone()),
    ] {
        seed_execution(store, work, dec, "start", 1, term, prof)?;
    }

    let usage_event = SessionEventRecord::new(SessionEventRecordInput {
        schema_version: SESSION_EVENT_SCHEMA_VERSION,
        event_id: NativeEventId::parse("evt-tok-1")?,
        source: SessionEventSource::ClaudeCode,
        session: SessionId::parse("sess-1")?,
        terminal_id: Some(HerdrId::parse("term-1")?),
        attempt: nz32(1)?,
        timestamp: ts("2026-12-23T10:02:00Z")?,
        kind: SessionEventKind::Stop,
        error_class: SafeErrorClass::None,
        token_usage: Some(ReportedTokenUsage {
            input_tokens: 1800,
            output_tokens: 600,
            cache_read_tokens: None,
            cache_write_tokens: None,
            total_tokens: Some(2400),
        }),
    })?;
    write_record(store.paths(), &usage_event)?;
    Ok(())
}

fn phase1_herdr() -> Result<HerdrSnapshot, Box<dyn Error>> {
    make_herdr(vec![
        make_agent(
            "term-1",
            "acme-corp/service#1",
            AgentStatus::Working,
            Some(1),
        )?,
        make_agent(
            "term-2",
            "acme-corp/service#2",
            AgentStatus::Working,
            Some(1),
        )?,
        make_agent("term-3", "acme-corp/service#3", AgentStatus::Done, Some(2))?,
        make_agent(
            "term-4",
            "acme-corp/service#4",
            AgentStatus::Working,
            Some(1),
        )?,
        make_agent(
            "term-5",
            "acme-corp/service#5",
            AgentStatus::Working,
            Some(1),
        )?,
        make_agent(
            "term-6",
            "acme-corp/service#6",
            AgentStatus::Working,
            Some(1),
        )?,
    ])
}

fn seed_end_to_end_scenario(store: &StateStore, policies: &RunPolicies) -> TestResult {
    let qwen = profile("qwen", Harness::Claude, "qwen3-coder", "local");
    let codex = profile("codex", Harness::Codex, "gpt-5", "codex");

    let adapter1 = StaticAdapter(phase1_adapter()?);
    let herdr1 = StaticHerdr(phase1_herdr()?);
    run_pass_with_sources(
        store,
        ts("2026-12-23T10:00:00Z")?,
        &herdr1,
        &[&adapter1],
        &StaticCodexbar,
        &DisabledWakeupDispatcher,
        policies,
    )?;

    seed_initial_executions_and_usage(store, &qwen, &codex)?;

    run_pass_with_sources(
        store,
        ts("2026-12-23T10:05:00Z")?,
        &herdr1,
        &[&adapter1],
        &StaticCodexbar,
        &DisabledWakeupDispatcher,
        policies,
    )?;

    seed_execution(
        store,
        "acme-corp/service#2",
        "dec-2b",
        "ci_fix",
        2,
        "term-2",
        qwen,
    )?;
    seed_execution(
        store,
        "acme-corp/service#4",
        "dec-4b",
        "ci_fix",
        2,
        "term-4",
        codex,
    )?;
    let adapter3 = StaticAdapter(phase3_adapter()?);
    let herdr3 = StaticHerdr(make_herdr(vec![
        make_agent("term-2", "acme-corp/service#2", AgentStatus::Done, Some(2))?,
        make_agent("term-4", "acme-corp/service#4", AgentStatus::Done, Some(2))?,
        make_agent(
            "term-6",
            "acme-corp/service#6",
            AgentStatus::Working,
            Some(1),
        )?,
    ])?);
    run_pass_with_sources(
        store,
        ts("2026-12-23T10:12:00Z")?,
        &herdr3,
        &[&adapter3],
        &StaticCodexbar,
        &DisabledWakeupDispatcher,
        policies,
    )?;

    seed_cleanup_merge(store, 101, "1111111111111111111111111111111111111111")?;
    run_pass_with_sources(
        store,
        ts("2026-12-23T10:15:00Z")?,
        &herdr3,
        &[&adapter3],
        &StaticCodexbar,
        &DisabledWakeupDispatcher,
        policies,
    )?;
    Ok(())
}

fn assert_status_json_metrics(status_json: &Value) -> TestResult {
    let m = status_json
        .pointer("/metrics/autonomous_outcomes")
        .ok_or("missing autonomous_outcomes")?;
    assert_eq!(m.pointer("/enabled"), Some(&json!(true)));
    assert_eq!(m.pointer("/sample_size/total_tasks"), Some(&json!(6)));
    assert_eq!(m.pointer("/sample_size/resolved_tasks"), Some(&json!(5)));
    assert_eq!(m.pointer("/sample_size/merged_tasks"), Some(&json!(4)));
    assert_eq!(m.pointer("/sample_size/abandoned_tasks"), Some(&json!(1)));
    assert_eq!(m.pointer("/sample_size/pending_tasks"), Some(&json!(1)));
    assert_eq!(
        m.pointer("/sample_size/mixed_profile_tasks"),
        Some(&json!(1))
    );
    assert_eq!(
        m.pointer("/overall/autonomous_merged_tasks"),
        Some(&json!(3))
    );
    assert_eq!(
        m.pointer("/overall/manual_review_merged_tasks"),
        Some(&json!(1))
    );
    assert_eq!(
        m.pointer("/overall/first_ci_observed_tasks"),
        Some(&json!(4))
    );
    assert_eq!(m.pointer("/overall/first_ci_passed_tasks"), Some(&json!(2)));
    assert_eq!(m.pointer("/overall/total_retries"), Some(&json!(2)));
    assert_eq!(
        m.pointer("/overall/token_usage/total_tokens"),
        Some(&json!(2400))
    );
    assert_eq!(
        m.pointer("/by_profile/codex/token_usage/status"),
        Some(&json!("unknown"))
    );
    assert_eq!(
        m.pointer("/by_profile/codex/token_usage/total_tokens"),
        Some(&Value::Null)
    );
    assert_eq!(
        m.pointer("/mixed_profiles/by_combination/codex+qwen/sample_size"),
        Some(&json!(1))
    );
    assert_eq!(
        m.pointer("/by_profile/qwen/resolved_tasks"),
        Some(&json!(2))
    );
    assert_eq!(
        m.pointer("/by_profile/codex/resolved_tasks"),
        Some(&json!(2))
    );
    assert!(m.pointer("/observation_window/start").is_some());
    assert!(m.pointer("/observation_window/end").is_some());
    assert!(m.pointer("/denominators/autonomous_merge_rate").is_some());
    Ok(())
}

#[test]
fn end_to_end_status_json_status_and_top_expose_autonomous_outcome_aggregates() -> TestResult {
    let root = temp_dir("e2e-outcomes")?;
    let store = StateStore::new(&root, RunMode::Live);
    let policies = RunPolicies {
        planning: observe_only_policy()?,
        outcome_metrics: Some(OutcomeMetricsConfig {
            enabled: true,
            ..OutcomeMetricsConfig::default()
        }),
        ..RunPolicies::default()
    };
    seed_end_to_end_scenario(&store, &policies)?;

    let status_json: Value = serde_json::from_str(&run_cli_command(
        &root,
        &["status", "--json", "--at", "2026-12-23T10:15:30Z"],
    )?)?;
    assert_status_json_metrics(&status_json)?;

    let human_status = run_cli_command(&root, &["status", "--at", "2026-12-23T10:15:30Z"])?;
    assert!(human_status.contains("Outcomes"), "{human_status}");
    assert!(human_status.contains("sample n=6"), "{human_status}");
    assert!(human_status.contains("pending 1"), "{human_status}");
    assert!(human_status.contains("coverage gaps"), "{human_status}");
    assert!(human_status.contains("tok=unknown"), "{human_status}");

    let top_default = run_cli_command(
        &root,
        &["top", "--snapshot", "--at", "2026-12-23T10:15:30Z"],
    )?;
    assert!(
        top_default.contains("Outcomes [2026-12-23..2026-12-23]"),
        "{top_default}"
    );
    assert!(top_default.contains("n=6 res=5 pend=1"), "{top_default}");
    assert!(top_default.contains("mixed=1"), "{top_default}");

    let top_metrics = run_cli_command(
        &root,
        &[
            "top",
            "--snapshot",
            "--view",
            "metrics",
            "--at",
            "2026-12-23T10:15:30Z",
        ],
    )?;
    for expected in [
        "Autonomous outcome metrics (observation-only)",
        "Sample size: 6 tasks",
        "Pending work (1)",
        "Missing coverage:",
        "Comparable workloads (identical task_class & version only)",
        "class=bug",
        "mixed",
        "unknown",
        "Workflow step attempts",
        "ticket/start",
        "ticket/ci_fix",
    ] {
        assert!(
            top_metrics.contains(expected),
            "missing {expected}:\n{top_metrics}"
        );
    }

    let _ = fs::remove_dir_all(&root);
    Ok(())
}
