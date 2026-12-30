use std::{
    error::Error,
    path::{Path, PathBuf},
};

use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, ConsumptionUnit,
    ErrorCode, Forge, HerdrId, NonEmptyText, PartialError, PartialErrorScope, RepositoryId,
    SCHEMA_VERSION, TicketKey, Timestamp,
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::{
    command::CommandOutput,
    herdr::{
        AgentSnapshot, AgentSnapshotInput, HerdrSnapshot, HerdrSnapshotInput, SnapshotCounters,
    },
};
use agent_supervisor_runtime::{
    lifecycle::GithubLifecycleRuntime,
    plan::PlanPolicy,
    run::{BlockedConfig, RunPassOptions, RunPassOutcome, execute_run_pass_with_lifecycle},
    self_update::{SelfUpdateRunConfig, SelfUpdateRunner},
};
use agent_supervisor_store::store::StateStore;

use super::{
    LinkedPrFixture, RecordingDispatcher, StaticAdapter, StaticHerdr, StubCodexbar,
    github_issues_adapter, github_issues_adapter_with_pr, trusted_policy,
};

pub(super) struct NoOpSelfUpdater {
    pub root: PathBuf,
}

impl SelfUpdateRunner for NoOpSelfUpdater {
    fn git(&self, _cwd: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let stdout = match args {
            ["rev-parse", "--show-toplevel"] => format!("{}\n", self.root.display()),
            ["symbolic-ref", "--quiet", "--short", "HEAD"] => "main\n".to_owned(),
            [
                "rev-parse",
                "--verify",
                "HEAD^{commit}" | "refs/remotes/origin/main^{commit}",
            ] => "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n".to_owned(),
            _ => String::new(),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }

    fn build_release(&self, _cwd: &Path) -> Result<CommandOutput, String> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn verify_binary(&self, _binary: &Path) -> Result<(), String> {
        Ok(())
    }

    fn validate_config(&self, _binary: &Path, _config_dir: &Path) -> Result<(), String> {
        Ok(())
    }
}

pub(super) fn policy_with_mode(
    repo: &str,
    mode: GithubLifecycleMode,
) -> Result<PlanPolicy, Box<dyn Error>> {
    let mut policy = trusted_policy(repo)?;
    let repo_id = RepositoryId::parse(repo)?;
    if !mode.is_legacy() {
        policy.github_lifecycle_modes.insert(repo_id, mode);
    }
    Ok(policy)
}

pub(super) fn default_options<'a>(
    policy: &'a PlanPolicy,
    wakeup: &'a WakeupPolicy,
) -> RunPassOptions<'a> {
    RunPassOptions {
        planning: policy,
        cleanup: None,
        self_update: None,
        policy: wakeup,
        blocked_config: BlockedConfig::default(),
        blocked_scope: None,
        budget_policy: None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "test harness helper forwards pass dependencies directly to execute_run_pass_with_lifecycle"
)]
pub(super) fn run_lifecycle_pass(
    store: &StateStore,
    at: Timestamp,
    herdr: &StaticHerdr,
    gh: &StaticAdapter,
    dispatcher: &RecordingDispatcher,
    runtime: &GithubLifecycleRuntime<'_>,
    policy: &PlanPolicy,
    self_update: Option<(&SelfUpdateRunConfig, &dyn SelfUpdateRunner)>,
) -> RunPassOutcome {
    let wakeup = WakeupPolicy::default();
    let codexbar = StubCodexbar::codex_eligible();
    let mut opts = default_options(policy, &wakeup);
    opts.self_update = self_update.map(|(cfg, _)| cfg);
    execute_run_pass_with_lifecycle(
        store,
        at,
        herdr,
        &[gh],
        &codexbar,
        dispatcher,
        self_update.map(|(_, runner)| runner),
        Some(runtime),
        opts,
    )
}

pub(super) fn herdr_with_agents(
    repo: &str,
    entries: &[(&str, u64, &str, Option<u64>)],
) -> Result<HerdrSnapshot, Box<dyn Error>> {
    let mut agents = Vec::with_capacity(entries.len());
    let mut active_issue_sessions = Vec::new();
    let mut counters = SnapshotCounters {
        workspaces: entries.len() as u64,
        tabs: entries.len() as u64,
        panes: entries.len() as u64,
        agents: entries.len() as u64,
        idle: 0,
        working: 0,
        blocked: 0,
        done: 0,
        unknown: 0,
    };
    for (idx, (terminal_id, issue_number, status, completion_seq)) in entries.iter().enumerate() {
        let parsed_status = status.parse::<AgentStatus>()?;
        let issue_key = TicketKey::parse(format!("{repo}#{issue_number}"))?;
        if matches!(
            parsed_status,
            AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown
        ) {
            active_issue_sessions.push(issue_key.clone());
        }
        match parsed_status {
            AgentStatus::Idle => counters.idle += 1,
            AgentStatus::Working => counters.working += 1,
            AgentStatus::Blocked => counters.blocked += 1,
            AgentStatus::Done => counters.done += 1,
            AgentStatus::Unknown => counters.unknown += 1,
        }
        agents.push(AgentSnapshot::new(AgentSnapshotInput {
            terminal_id: HerdrId::parse(*terminal_id)?,
            workspace_id: HerdrId::parse(format!("ws-{}", idx + 1))?,
            tab_id: HerdrId::parse(format!("tab-{}", idx + 1))?,
            pane_id: HerdrId::parse(format!("pane-{}", idx + 1))?,
            agent: Some(NonEmptyText::parse("codex")?),
            status: parsed_status,
            focused: false,
            revision: 2,
            state_change_seq: 2,
            completion_seq: *completion_seq,
            issue_key: Some(issue_key),
            repository: Some(RepositoryId::parse(repo)?),
        }));
    }
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: std::num::NonZeroU32::new(22).ok_or("protocol")?,
        counters,
        agents,
        active_issue_sessions,
    })?)
}

pub(super) fn herdr_with_single_agent(
    terminal_id: &str,
    repo: &str,
    issue_number: u64,
    status: &str,
    completion_seq: Option<u64>,
) -> Result<HerdrSnapshot, Box<dyn Error>> {
    herdr_with_agents(repo, &[(terminal_id, issue_number, status, completion_seq)])
}

pub(super) fn herdr_with_unresolved_workspace() -> Result<HerdrSnapshot, Box<dyn Error>> {
    let ws = HerdrId::parse("ws-unresolved")?;
    let snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: std::num::NonZeroU32::new(22).ok_or("protocol")?,
        counters: SnapshotCounters {
            workspaces: 1,
            tabs: 0,
            panes: 0,
            agents: 0,
            idle: 0,
            working: 0,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: Vec::new(),
        active_issue_sessions: Vec::new(),
    })?;
    Ok(snapshot.with_unresolved_workspaces(
        vec![ws.clone()],
        vec![PartialError::new(
            PartialErrorScope::HerdrWorkspace { workspace_id: ws },
            Some(ErrorCode::parse("herdr_timeout")?),
            NonEmptyText::parse("herdr workspace unresolved")?,
        )],
    ))
}

pub(super) fn degraded_github_adapter(
    repo: &str,
    numbers: &[u64],
    collected_at: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let base = github_issues_adapter(repo, numbers, collected_at.clone())?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at,
        tickets: base.tickets().to_vec(),
        pull_requests: base.pull_requests().to_vec(),
        partial_errors: vec![PartialError::new(
            PartialErrorScope::Repository {
                forge: Forge::Github,
                repository: RepositoryId::parse(repo)?,
            },
            Some(ErrorCode::parse("github_degraded")?),
            NonEmptyText::parse("github repository read degraded")?,
        )],
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
    })?)
}

pub(super) fn github_issues_with_open_pr_adapter(
    repo: &str,
    numbers: &[u64],
    pr_issue_number: u64,
    pr_number: u64,
    head_sha: &str,
    state: &str,
    collected_at: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let pr = LinkedPrFixture {
        issue_number: pr_issue_number,
        pr_number,
        head_sha,
        state,
    };
    github_issues_adapter_with_pr(repo, numbers, Some(&pr), collected_at)
}
