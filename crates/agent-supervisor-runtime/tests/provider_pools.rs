use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_config::{WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption,
    CiConclusion, CiRun, CiStatus, CircuitStatus, CommitSha, ConsumptionUnit, ExternalId, Forge,
    HerdrId, NativeEventId, NonEmptyText, Priority, ProviderPoolPolicy, ProviderPoolQuota,
    PullRequest, PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId,
    SCHEMA_VERSION, SESSION_EVENT_SCHEMA_VERSION, SafeErrorClass, SchedulingMetadata,
    SessionEventKind, SessionEventRecord, SessionEventRecordInput, SessionEventSource, SessionId,
    Ticket, TicketInput, TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_planning::{
    CapacityCaps, Reason, RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy,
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
        RunPassOptions, WakeupBatch, WakeupDispatcher, WakeupOutcome, execute_run_pass,
    },
};
use agent_supervisor_store::{
    planning::Execution,
    session_events::{SessionEventConfig, write_record},
    store::{RunLockAcquisition, RunMode, StateStore},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agent-supervisor-provider-pools-{label}-{}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn nz32(value: u32) -> Result<NonZeroU32, Box<dyn Error>> {
    NonZeroU32::new(value).ok_or_else(|| "expected non-zero u32".into())
}

struct StubHerdr(HerdrSnapshot);
impl HerdrSource for StubHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.0.clone())
    }
}

struct StubAdapter(AdapterResult);
impl AdapterSource for StubAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }
    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct OkCodexbar;
impl CodexbarRunner for OkCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        let stdout = match provider {
            Provider::Codex => {
                include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json")
            }
            Provider::Antigravity => {
                include_str!("../../../tests/fixtures/codexbar/antigravity_usage_ok.json")
            }
            Provider::Cursor => {
                include_str!("../../../tests/fixtures/codexbar/cursor_usage_ok.json")
            }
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
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        let stdout = match (provider, window) {
            (Provider::Codex, _) => {
                include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json")
            }
            (Provider::Antigravity, _) => {
                include_str!("../../../tests/fixtures/codexbar/antigravity_guard_ok.json")
            }
            (Provider::Cursor, GuardWindow::Session) => {
                include_str!("../../../tests/fixtures/codexbar/cursor_guard_session_ok.json")
            }
            (Provider::Cursor, GuardWindow::Weekly) => {
                include_str!("../../../tests/fixtures/codexbar/cursor_guard_weekly_ok.json")
            }
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }
}

struct RecordingDispatcher {
    sent: RefCell<Vec<String>>,
}

impl RecordingDispatcher {
    const fn new() -> Self {
        Self {
            sent: RefCell::new(Vec::new()),
        }
    }

    fn sent_ids(&self) -> Vec<String> {
        self.sent.borrow().clone()
    }
}

impl WakeupDispatcher for RecordingDispatcher {
    fn uses_webhook_for_planned_dispatch(&self) -> bool {
        false
    }

    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        for decision in &batch.decisions {
            self.sent.borrow_mut().push(decision.id().to_string());
        }
        Ok(WakeupOutcome::Sent)
    }
}

fn empty_herdr() -> Result<HerdrSnapshot, Box<dyn Error>> {
    herdr_with_agents(Vec::new())
}

fn herdr_with_agents(agents: Vec<AgentSnapshot>) -> Result<HerdrSnapshot, Box<dyn Error>> {
    let active_issue_sessions: Vec<_> = agents
        .iter()
        .filter(|agent| {
            matches!(
                agent.status(),
                AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown
            )
        })
        .filter_map(|agent| agent.issue_key().cloned())
        .collect();
    let counters = SnapshotCounters {
        workspaces: agents.len() as u64,
        tabs: agents.len() as u64,
        panes: agents.len() as u64,
        agents: agents.len() as u64,
        idle: agents
            .iter()
            .filter(|a| a.status() == AgentStatus::Idle)
            .count() as u64,
        working: agents
            .iter()
            .filter(|a| a.status() == AgentStatus::Working)
            .count() as u64,
        blocked: agents
            .iter()
            .filter(|a| a.status() == AgentStatus::Blocked)
            .count() as u64,
        done: agents
            .iter()
            .filter(|a| a.status() == AgentStatus::Done)
            .count() as u64,
        unknown: agents
            .iter()
            .filter(|a| a.status() == AgentStatus::Unknown)
            .count() as u64,
    };
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.0")?,
        protocol: nz32(1)?,
        counters,
        agents,
        active_issue_sessions,
    })?)
}

fn make_agent(
    terminal: &str,
    kind: &str,
    status: AgentStatus,
    issue_key: &str,
    repo: &str,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal)?,
        workspace_id: HerdrId::parse(format!("ws-{terminal}"))?,
        tab_id: HerdrId::parse(format!("tab-{terminal}"))?,
        pane_id: HerdrId::parse(format!("pane-{terminal}"))?,
        agent: Some(NonEmptyText::parse(kind)?),
        status,
        focused: false,
        revision: 1,
        state_change_seq: 2,
        completion_seq: (status == AgentStatus::Done).then_some(1),
        issue_key: Some(TicketKey::parse(issue_key)?),
        repository: Some(RepositoryId::parse(repo)?),
    }))
}

fn make_ticket(
    repo: &str,
    number: u64,
    ts: &str,
    priority: Priority,
) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(format!("{repo}-{number}"))?,
        key: TicketKey::parse(format!("{repo}#{number}"))?,
        title: NonEmptyText::parse(format!("Task {number} in {repo}"))?,
        state: TicketState::parse("open")?,
        coordinator: None,
        updated_at: Timestamp::parse(ts)?,
        has_open_pull_request: false,
        comments: Vec::new(),
        scheduling: SchedulingMetadata {
            author: Some("work-bot".into()),
            assignees: vec!["work-bot".into()],
            priority,
            complete: true,
            ..SchedulingMetadata::default()
        },
    })?)
}

fn attach_qwen_execution(
    store: &StateStore,
    policy: &PlanPolicy,
    work_id: &str,
    terminal_id: &str,
) -> Result<(), Box<dyn Error>> {
    let qwen_profile = policy
        .workflow_resolutions
        .get(&RepositoryId::parse("acme/qwen-repo")?)
        .and_then(|res| res.profile("ticket", "start"))
        .ok_or("qwen profile")?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state.planning_mut().profiled_work.insert(work_id.into());
    state.planning_mut().executions.insert(
        work_id.into(),
        Execution {
            profile: Some(qwen_profile),
            decision_id: "exec-qwen-99".into(),
            workflow: "ticket".into(),
            step: "start".into(),
            terminal_id: terminal_id.into(),
            before_seq: 1,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: false,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

fn make_adapter(collected_at: &str, tickets: Vec<Ticket>) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: Timestamp::parse(collected_at)?,
        pull_requests: Vec::new(),
        tickets,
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

fn make_event(
    event_id: &str,
    session: &str,
    terminal_id: Option<&str>,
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
        attempt: nz32(1)?,
        timestamp: Timestamp::parse(timestamp)?,
        kind,
        error_class,
        token_usage: None,
    })?)
}

const SHARED_POOL_SOURCES_JSON: &str = r#"{
  "contexts": {
    "work": {
      "github": {
        "repos": ["acme/qwen-repo", "acme/oss-repo", "acme/codex-repo"],
        "bots": ["work-bot"],
        "worktrees": []
      }
    }
  }
}"#;

const SHARED_POOL_WORKFLOWS_TOML: &str = r#"version = 1
skills = ["implement"]

[global.caps]
active_agents = 5
open_tasks = 10
active_per_repo = 2
new_starts_per_pass = 5

[global.defaults]
workflows = ["ticket"]

[profiles.qwen]
harness = "claude"
model = "qwen3-coder"
provider_pool = "local"

[profiles.oss]
harness = "claude"
model = "gpt-oss-120b"
provider_pool = "local"

[profiles.codex]
harness = "codex"
model = "gpt-5"
provider_pool = "codex"

[provider_pools.local]
active_agents = 1
failure_threshold = 2
cooldown_secs = 300
quota = "none"

[provider_pools.codex]
active_agents = 2
failure_threshold = 2
cooldown_secs = 300

[workflows.ticket.steps.start]
on = ["ticket_ready"]
when = ["assigned"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id"]
required_variables = ["repo"]
profile = "qwen"

[[rules]]
context = "work"
forge = "github"
repo = "acme/oss-repo"
[rules.config.steps.ticket.start]
profile = "oss"

[[rules]]
context = "work"
forge = "github"
repo = "acme/codex-repo"
[rules.config.steps.ticket.start]
profile = "codex"
"#;

fn write_shared_pool_config(root: &Path) -> Result<PlanPolicy, Box<dyn Error>> {
    let config_dir = root.join("config");
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(
        config_dir.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}.\n",
    )?;
    fs::write(config_dir.join("sources.json"), SHARED_POOL_SOURCES_JSON)?;
    fs::write(
        config_dir.join("workflows.toml"),
        SHARED_POOL_WORKFLOWS_TOML,
    )?;

    let loaded = WorkflowConfig::load(&config_dir)?;
    let mut policy = PlanPolicy {
        caps: CapacityCaps {
            active_agents: 5,
            open_tasks: 10,
            active_per_repo: 2,
            new_starts_per_pass: 5,
        },
        provider_pools: loaded.provider_pools().clone(),
        ..PlanPolicy::default()
    };
    for repo in ["acme/qwen-repo", "acme/oss-repo", "acme/codex-repo"] {
        let id = RepositoryId::parse(repo)?;
        policy.repositories.insert(
            id.clone(),
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("work-bot".into()),
                active_cap: None,
            },
        );
        let resolution =
            loaded.resolve_with_origins("work", WorkflowForge::Github, repo, Some("work-bot"))?;
        policy.workflow_resolutions.insert(id, resolution);
    }
    Ok(policy)
}

fn run_pass(
    store: &StateStore,
    now: &str,
    herdr: &HerdrSnapshot,
    adapter: &AdapterResult,
    policy: &PlanPolicy,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
    let wakeup = WakeupPolicy::default()
        .with_min_interval(std::time::Duration::ZERO)
        .and_then(|p| p.with_max_wakeups_per_hour(100))
        .map_err(|_| RunError::InvalidConfig {
            reason: "invalid test wakeup policy",
        })?;
    let herdr_src = StubHerdr(herdr.clone());
    let adapter_src = StubAdapter(adapter.clone());
    let adapters: [&dyn AdapterSource; 1] = [&adapter_src];
    execute_run_pass(
        store,
        Timestamp::parse(now).map_err(RunError::Validation)?,
        &herdr_src,
        &adapters,
        &OkCodexbar,
        dispatcher,
        RunPassOptions {
            planning: policy,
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
            session_events: SessionEventConfig::default(),
        },
    )
}

#[test]
fn simultaneous_qwen_and_gpt_oss_respect_one_shared_cap_while_other_providers_stay_eligible()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("shared-cap")?;
    let policy = write_shared_pool_config(&root)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let adapter = make_adapter(
        "2026-12-15T14:00:00Z",
        vec![
            make_ticket("acme/qwen-repo", 1, "2026-12-15T13:50:00Z", Priority::P1)?,
            make_ticket("acme/oss-repo", 2, "2026-12-15T13:55:00Z", Priority::P2)?,
            make_ticket("acme/codex-repo", 3, "2026-12-15T13:56:00Z", Priority::P2)?,
        ],
    )?;

    let report = run_pass(
        &store,
        "2026-12-15T14:00:00Z",
        &empty_herdr()?,
        &adapter,
        &policy,
        &DisabledWakeupDispatcher,
    )?;
    let plan = report.plan.ok_or("expected plan")?;
    let by_work: BTreeMap<_, _> = plan
        .items
        .iter()
        .map(|item| (item.candidate.work_id.as_str(), item.reason))
        .collect();
    assert_eq!(by_work.get("acme/qwen-repo#1"), Some(&Reason::Selected));
    assert_eq!(
        by_work.get("acme/oss-repo#2"),
        Some(&Reason::ProviderCapacity)
    );
    assert_eq!(by_work.get("acme/codex-repo#3"), Some(&Reason::Selected));

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn trip_local_circuit(
    store: &StateStore,
    policy: &PlanPolicy,
    tickets_t0: &AdapterResult,
) -> Result<(), Box<dyn Error>> {
    let running_qwen = herdr_with_agents(vec![make_agent(
        "term-qwen",
        "claude",
        AgentStatus::Working,
        "acme/qwen-repo#99",
        "acme/qwen-repo",
    )?])?;
    run_pass(
        store,
        "2026-12-15T14:00:00Z",
        &running_qwen,
        tickets_t0,
        policy,
        &DisabledWakeupDispatcher,
    )?;
    attach_qwen_execution(store, policy, "acme/qwen-repo#99", "term-qwen")?;

    for (id, ts, err) in [
        (
            "evt-outage-1",
            "2026-12-15T14:00:30Z",
            SafeErrorClass::ProviderOutage,
        ),
        (
            "evt-outage-2",
            "2026-12-15T14:00:45Z",
            SafeErrorClass::Timeout,
        ),
    ] {
        write_record(
            store.paths(),
            &make_event(
                id,
                "sess-qwen",
                Some("term-qwen"),
                ts,
                SessionEventKind::ApiError,
                err,
            )?,
        )?;
    }
    let tripped = run_pass(
        store,
        "2026-12-15T14:01:00Z",
        &empty_herdr()?,
        tickets_t0,
        policy,
        &DisabledWakeupDispatcher,
    )?;
    assert!(
        tripped
            .plan
            .ok_or("tripped plan")?
            .items
            .iter()
            .any(|item| {
                item.candidate.work_id == "acme/qwen-repo#1"
                    && item.reason == Reason::ProviderOutage
                    && item.next_retry_at.as_ref().map(Timestamp::as_str)
                        == Some("2026-12-15T14:06:00Z")
            })
    );
    Ok(())
}

#[test]
fn fake_clock_replays_outage_restart_cooldown_single_probe_reopen_and_recovery()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("circuit-replay")?;
    let policy = write_shared_pool_config(&root)?;
    let state_root = root.join("state");
    let store = StateStore::new(&state_root, RunMode::Live);
    let tickets_t0 = make_adapter(
        "2026-12-15T14:00:00Z",
        vec![
            make_ticket("acme/qwen-repo", 1, "2026-12-15T13:50:00Z", Priority::P1)?,
            make_ticket("acme/oss-repo", 2, "2026-12-15T13:55:00Z", Priority::P2)?,
            make_ticket("acme/codex-repo", 3, "2026-12-15T13:56:00Z", Priority::P2)?,
        ],
    )?;
    trip_local_circuit(&store, &policy, &tickets_t0)?;

    let restarted = StateStore::new(&state_root, RunMode::Live);
    let during = run_pass(
        &restarted,
        "2026-12-15T14:03:00Z",
        &empty_herdr()?,
        &tickets_t0,
        &policy,
        &DisabledWakeupDispatcher,
    )?;
    let during_plan = during.plan.ok_or("during plan")?;
    for work in ["acme/qwen-repo#1", "acme/oss-repo#2"] {
        let item = during_plan
            .items
            .iter()
            .find(|i| i.candidate.work_id == work)
            .ok_or("local item")?;
        assert_eq!(item.reason, Reason::ProviderOutage);
        assert_eq!(
            item.next_retry_at.as_ref().map(Timestamp::as_str),
            Some("2026-12-15T14:06:00Z")
        );
    }
    assert!(
        during_plan.items.iter().any(|i| {
            i.candidate.work_id == "acme/codex-repo#3" && i.reason == Reason::Selected
        })
    );

    let probe1 = RecordingDispatcher::new();
    let probe_pass = run_pass(
        &restarted,
        "2026-12-15T14:06:00Z",
        &empty_herdr()?,
        &make_adapter(
            "2026-12-15T14:06:00Z",
            vec![
                make_ticket("acme/qwen-repo", 1, "2026-12-15T13:50:00Z", Priority::P1)?,
                make_ticket("acme/oss-repo", 2, "2026-12-15T13:55:00Z", Priority::P2)?,
            ],
        )?,
        &policy,
        &probe1,
    )?;
    let probe_plan = probe_pass.plan.ok_or("probe plan")?;
    assert_eq!(
        probe_plan
            .items
            .iter()
            .find(|i| i.candidate.work_id == "acme/qwen-repo#1")
            .map(|i| i.reason),
        Some(Reason::Selected)
    );
    assert_eq!(
        probe_plan
            .items
            .iter()
            .find(|i| i.candidate.work_id == "acme/oss-repo#2")
            .map(|i| i.reason),
        Some(Reason::ProviderOutage)
    );
    assert_eq!(probe1.sent_ids().len(), 1);
    let half_open = restarted
        .load_state()?
        .ok_or("state")?
        .planning()
        .provider_circuits
        .get("local")
        .cloned()
        .ok_or("local circuit")?;
    assert_eq!(half_open.status, CircuitStatus::HalfOpen);
    assert_eq!(half_open.probe_work_id.as_deref(), Some("acme/qwen-repo#1"));

    verify_probe_reopen_and_recovery(&restarted, &policy)?;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn verify_probe_reopen_and_recovery(
    restarted: &StateStore,
    policy: &PlanPolicy,
) -> Result<(), Box<dyn Error>> {
    verify_failed_probe_reopens(restarted, policy)?;
    verify_second_probe_recovers(restarted, policy)
}

fn verify_failed_probe_reopens(
    restarted: &StateStore,
    policy: &PlanPolicy,
) -> Result<(), Box<dyn Error>> {
    write_record(
        restarted.paths(),
        &make_event(
            "evt-probe-fail",
            "sess-qwen",
            None,
            "2026-12-15T14:06:30Z",
            SessionEventKind::ApiError,
            SafeErrorClass::NetworkError,
        )?,
    )?;
    let reopened = run_pass(
        restarted,
        "2026-12-15T14:07:00Z",
        &empty_herdr()?,
        &make_adapter(
            "2026-12-15T14:07:00Z",
            vec![make_ticket(
                "acme/oss-repo",
                2,
                "2026-12-15T13:55:00Z",
                Priority::P2,
            )?],
        )?,
        policy,
        &DisabledWakeupDispatcher,
    )?;
    let open_again = restarted
        .load_state()?
        .ok_or("reopened state")?
        .planning()
        .provider_circuits
        .get("local")
        .cloned()
        .ok_or("reopened circuit")?;
    assert_eq!(open_again.status, CircuitStatus::Open);
    assert_eq!(
        open_again.cooldown_until.as_ref().map(Timestamp::as_str),
        Some("2026-12-15T14:12:00Z")
    );
    assert!(reopened.plan.ok_or("reopened plan")?.items.iter().any(|i| {
        i.candidate.work_id == "acme/oss-repo#2"
            && i.reason == Reason::ProviderOutage
            && i.next_retry_at.as_ref().map(Timestamp::as_str) == Some("2026-12-15T14:12:00Z")
    }));
    Ok(())
}

fn verify_second_probe_recovers(
    restarted: &StateStore,
    policy: &PlanPolicy,
) -> Result<(), Box<dyn Error>> {
    let probe2 = RecordingDispatcher::new();
    run_pass(
        restarted,
        "2026-12-15T14:12:00Z",
        &empty_herdr()?,
        &make_adapter(
            "2026-12-15T14:12:00Z",
            vec![make_ticket(
                "acme/oss-repo",
                2,
                "2026-12-15T13:55:00Z",
                Priority::P2,
            )?],
        )?,
        policy,
        &probe2,
    )?;
    assert_eq!(probe2.sent_ids().len(), 1);

    let done_probe = herdr_with_agents(vec![make_agent(
        "term-oss-probe",
        "claude",
        AgentStatus::Done,
        "acme/oss-repo#2",
        "acme/oss-repo",
    )?])?;
    let recovered = run_pass(
        restarted,
        "2026-12-15T14:13:00Z",
        &done_probe,
        &make_adapter(
            "2026-12-15T14:13:00Z",
            vec![make_ticket(
                "acme/oss-repo",
                5,
                "2026-12-15T14:12:30Z",
                Priority::P2,
            )?],
        )?,
        policy,
        &DisabledWakeupDispatcher,
    )?;
    assert!(
        !restarted
            .load_state()?
            .ok_or("recovered state")?
            .planning()
            .provider_circuits
            .contains_key("local")
    );
    assert!(
        recovered
            .plan
            .ok_or("recovered plan")?
            .items
            .iter()
            .any(|i| { i.candidate.work_id == "acme/oss-repo#5" && i.reason == Reason::Selected })
    );
    Ok(())
}

fn write_non_tripping_events(store: &StateStore) -> Result<(), Box<dyn Error>> {
    for (id, ts, kind, err) in [
        (
            "e-perm-1",
            "2026-12-15T14:00:10Z",
            SessionEventKind::PermissionWait,
            SafeErrorClass::None,
        ),
        (
            "e-perm-2",
            "2026-12-15T14:00:15Z",
            SessionEventKind::PermissionWait,
            SafeErrorClass::None,
        ),
        (
            "e-tool-1",
            "2026-12-15T14:00:20Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        ),
        (
            "e-tool-2",
            "2026-12-15T14:00:25Z",
            SessionEventKind::ToolFailure,
            SafeErrorClass::Timeout,
        ),
        (
            "e-api-rate",
            "2026-12-15T14:00:30Z",
            SessionEventKind::ApiError,
            SafeErrorClass::RateLimit,
        ),
        (
            "e-api-bad",
            "2026-12-15T14:00:35Z",
            SessionEventKind::ApiError,
            SafeErrorClass::InvalidRequest,
        ),
        (
            "e-infra-once",
            "2026-12-15T14:00:40Z",
            SessionEventKind::ApiError,
            SafeErrorClass::ProviderOutage,
        ),
    ] {
        write_record(
            store.paths(),
            &make_event(id, "sess-1", Some("term-qwen"), ts, kind, err)?,
        )?;
    }
    Ok(())
}

#[test]
fn permission_waits_tool_failures_and_duplicate_errors_do_not_trip_circuit()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("non-tripping")?;
    let policy = write_shared_pool_config(&root)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let adapter = make_adapter(
        "2026-12-15T14:00:00Z",
        vec![make_ticket(
            "acme/qwen-repo",
            1,
            "2026-12-15T13:50:00Z",
            Priority::P1,
        )?],
    )?;
    let herdr = herdr_with_agents(vec![make_agent(
        "term-qwen",
        "claude",
        AgentStatus::Working,
        "acme/qwen-repo#99",
        "acme/qwen-repo",
    )?])?;
    run_pass(
        &store,
        "2026-12-15T14:00:00Z",
        &herdr,
        &adapter,
        &policy,
        &DisabledWakeupDispatcher,
    )?;
    attach_qwen_execution(&store, &policy, "acme/qwen-repo#99", "term-qwen")?;
    write_non_tripping_events(&store)?;
    run_pass(
        &store,
        "2026-12-15T14:01:00Z",
        &herdr,
        &adapter,
        &policy,
        &DisabledWakeupDispatcher,
    )?;

    write_record(
        store.paths(),
        &make_event(
            "e-infra-once",
            "sess-1",
            Some("term-qwen"),
            "2026-12-15T14:00:40Z",
            SessionEventKind::ApiError,
            SafeErrorClass::ProviderOutage,
        )?,
    )?;
    let after_dup = run_pass(
        &store,
        "2026-12-15T14:02:00Z",
        &empty_herdr()?,
        &adapter,
        &policy,
        &DisabledWakeupDispatcher,
    )?;
    assert_eq!(
        after_dup.session_events.as_ref().map(|r| r.duplicate),
        Some(1)
    );
    let persisted = store.load_state()?.ok_or("state")?;
    let circuit = persisted
        .planning()
        .provider_circuits
        .get("local")
        .ok_or("expected failure counter")?;
    assert_eq!(circuit.status, CircuitStatus::Closed);
    assert_eq!(circuit.consecutive_failures, 1);
    assert!(after_dup.plan.ok_or("plan")?.items.iter().any(|item| {
        item.candidate.work_id == "acme/qwen-repo#1" && item.reason == Reason::Selected
    }));
    assert_observe_and_measured_quota_guards(&store, &adapter, policy)?;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn assert_observe_and_measured_quota_guards(
    store: &StateStore,
    adapter: &AdapterResult,
    mut observe_policy: PlanPolicy,
) -> Result<(), Box<dyn Error>> {
    for rule in observe_policy.repositories.values_mut() {
        rule.policy = RepositoryPolicy::Observe;
    }
    let observe_dispatcher = RecordingDispatcher::new();
    let observe_pass = run_pass(
        store,
        "2026-12-15T14:03:00Z",
        &empty_herdr()?,
        adapter,
        &observe_policy,
        &observe_dispatcher,
    )?;
    assert!(observe_dispatcher.sent_ids().is_empty());
    assert!(
        observe_pass
            .plan
            .ok_or("observe plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::Observe)
    );

    let mut no_opt_in = PlanPolicy {
        provider_pools: BTreeMap::from([(
            "local".to_owned(),
            ProviderPoolPolicy {
                active_agents: Some(1),
                failure_threshold: None,
                cooldown_secs: None,
                quota: ProviderPoolQuota::Measured,
            },
        )]),
        ..observe_policy
    };
    for rule in no_opt_in.repositories.values_mut() {
        rule.policy = RepositoryPolicy::Trusted;
    }
    let unknown_quota = run_pass(
        store,
        "2026-12-15T14:04:00Z",
        &empty_herdr()?,
        adapter,
        &no_opt_in,
        &DisabledWakeupDispatcher,
    )?;
    assert!(
        unknown_quota
            .plan
            .ok_or("unknown quota plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::QuotaUnknown)
    );
    Ok(())
}

#[test]
fn ci_failures_never_trip_provider_circuits() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ci-no-trip")?;
    let policy = write_shared_pool_config(&root)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let repo = RepositoryId::parse("acme/qwen-repo")?;
    let pr = PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: repo,
        number: PullRequestNumber::new(7)?,
        title: NonEmptyText::parse("Fix feature")?,
        author: ActorId::parse("work-bot")?,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?,
        updated_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
        ci_runs: vec![CiRun::new(
            ExternalId::parse("ci-1")?,
            NonEmptyText::parse("rust")?,
            1,
            CiStatus::Completed,
            Some(CiConclusion::Failure),
            Some(Timestamp::parse("2026-12-15T14:00:00Z")?),
        )?],
        reviews: Vec::new(),
        threads: Vec::new(),
        comments: Vec::new(),
        tasks: Vec::new(),
    })?;
    let adapter = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
        pull_requests: vec![pr],
        tickets: vec![make_ticket(
            "acme/qwen-repo",
            1,
            "2026-12-15T13:50:00Z",
            Priority::P1,
        )?],
        partial_errors: Vec::new(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            1,
            Some(4999),
            Some(5000),
            None,
        )?,
    })?;

    run_pass(
        &store,
        "2026-12-15T14:00:00Z",
        &empty_herdr()?,
        &adapter,
        &policy,
        &DisabledWakeupDispatcher,
    )?;
    let second = run_pass(
        &store,
        "2026-12-15T14:02:00Z",
        &empty_herdr()?,
        &adapter,
        &policy,
        &DisabledWakeupDispatcher,
    )?;
    let persisted = store.load_state()?.ok_or("state")?;
    assert!(persisted.planning().provider_circuits.is_empty());
    assert!(second.plan.ok_or("plan")?.items.iter().any(|item| {
        item.candidate.work_id == "acme/qwen-repo#1" && item.reason == Reason::Selected
    }));
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
