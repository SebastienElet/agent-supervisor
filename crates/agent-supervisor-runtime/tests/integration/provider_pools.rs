use std::{error::Error, fs, num::NonZeroU32, path::Path};

use agent_supervisor_config::{WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::{
    AdapterResult, AgentStatus, ExternalId, HerdrId, NonEmptyText, Priority, RepositoryId,
    SCHEMA_VERSION, SchedulingMetadata, Ticket, TicketInput, TicketKey, TicketState, Timestamp,
    Tracker,
};
use agent_supervisor_planning::{
    CapacityCaps, RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy,
};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentSnapshotInput, HerdrSnapshot, HerdrSnapshotInput, SnapshotCounters,
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{
        AdapterSource, BlockedConfig, RunError, RunPassOptions, RunReport, WakeupDispatcher,
        execute_run_pass,
    },
};
use agent_supervisor_store::store::{RunMode, StateStore};

use crate::runtime_support::{
    adapter::{StaticAdapter, github_adapter},
    codexbar::StubCodexbar,
    herdr::StaticHerdr,
    temp_root::TempRoot,
    ts,
};

mod circuit_probe;
mod circuit_replay;
mod guards;
mod shared_cap;

const SHARED_POOL_CONFIG_TOML: &str = r#"version = 1
skills = ["implement"]

[caps]
active_agents = 5
open_tasks = 10
active_per_repo = 2
new_starts_per_pass = 5

[defaults]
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

[contexts.work]
bots = ["work-bot"]

[contexts.work.repositories."acme/qwen-repo"]
forge = "github"

[contexts.work.repositories."acme/oss-repo"]
forge = "github"
[contexts.work.repositories."acme/oss-repo".steps.ticket.start]
profile = "oss"

[contexts.work.repositories."acme/codex-repo"]
forge = "github"
[contexts.work.repositories."acme/codex-repo".steps.ticket.start]
profile = "codex"
"#;

struct PoolHarness {
    _root: TempRoot,
    state_root: std::path::PathBuf,
    policy: PlanPolicy,
    store: StateStore,
}

impl PoolHarness {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let root = TempRoot::new("provider-pools", label)?;
        let policy = write_shared_pool_config(root.path())?;
        let state_root = root.join("state");
        let store = StateStore::new(&state_root, RunMode::Live);
        Ok(Self {
            _root: root,
            state_root,
            policy,
            store,
        })
    }
}

fn write_shared_pool_config(root: &Path) -> Result<PlanPolicy, Box<dyn Error>> {
    let config_dir = root.join("config");
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(
        config_dir.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}.\n",
    )?;
    fs::write(config_dir.join("config.toml"), SHARED_POOL_CONFIG_TOML)?;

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
    let count = u64::try_from(agents.len())?;
    let by_status = |status: AgentStatus| -> Result<u64, Box<dyn Error>> {
        Ok(u64::try_from(
            agents.iter().filter(|a| a.status() == status).count(),
        )?)
    };
    let counters = SnapshotCounters {
        workspaces: count,
        tabs: count,
        panes: count,
        agents: count,
        idle: by_status(AgentStatus::Idle)?,
        working: by_status(AgentStatus::Working)?,
        blocked: by_status(AgentStatus::Blocked)?,
        done: by_status(AgentStatus::Done)?,
        unknown: by_status(AgentStatus::Unknown)?,
    };
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.0")?,
        protocol: NonZeroU32::new(1).ok_or("expected non-zero u32")?,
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
    at: &str,
    priority: Priority,
) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(format!("{repo}-{number}"))?,
        key: TicketKey::parse(format!("{repo}#{number}"))?,
        title: NonEmptyText::parse(format!("Task {number} in {repo}"))?,
        state: TicketState::parse("open")?,
        coordinator: None,
        updated_at: ts(at)?,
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

fn make_adapter(collected_at: &str, tickets: Vec<Ticket>) -> Result<AdapterResult, Box<dyn Error>> {
    github_adapter(&ts(collected_at)?, Vec::new(), tickets, Vec::new())
}

fn three_repo_adapter(collected_at: &str) -> Result<AdapterResult, Box<dyn Error>> {
    make_adapter(
        collected_at,
        vec![
            make_ticket("acme/qwen-repo", 1, "2026-12-15T13:50:00Z", Priority::P1)?,
            make_ticket("acme/oss-repo", 2, "2026-12-15T13:55:00Z", Priority::P2)?,
            make_ticket("acme/codex-repo", 3, "2026-12-15T13:56:00Z", Priority::P2)?,
        ],
    )
}

fn run_pool_pass(
    store: &StateStore,
    now: &str,
    herdr: &HerdrSnapshot,
    adapter: &AdapterResult,
    policy: &PlanPolicy,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, RunError> {
    let wakeup = WakeupPolicy::default()
        .with_min_interval(std::time::Duration::ZERO)
        .and_then(|p| p.with_max_wakeups_per_hour(100))
        .map_err(|_| RunError::InvalidConfig {
            reason: "invalid test wakeup policy",
        })?;
    let herdr_src = StaticHerdr::from_snapshot(herdr.clone());
    let adapter_src = StaticAdapter::ok(adapter.clone());
    let adapters: [&dyn AdapterSource; 1] = [&adapter_src];
    execute_run_pass(
        store,
        Timestamp::parse(now).map_err(RunError::Validation)?,
        &herdr_src,
        &adapters,
        &StubCodexbar::all_providers(),
        dispatcher,
        RunPassOptions {
            planning: policy,
            cleanup: None,
            self_update: None,
            policy: &wakeup,
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
        },
    )
}
