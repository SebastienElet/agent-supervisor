use std::{cell::RefCell, error::Error};

use agent_supervisor_collect::github::{GithubRepo, RawGraphqlResponse, parse_graphql_response};
use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, ConsumptionUnit,
    ErrorCode, Forge, HerdrId, NonEmptyText, PartialError, PartialErrorScope, RepositoryId,
    SCHEMA_VERSION, TicketKey, Timestamp,
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    herdr::{
        AgentSnapshot, AgentSnapshotInput, HerdrSnapshot, HerdrSnapshotInput, SnapshotCounters,
    },
    route::{CodexbarRunner, GuardWindow, Provider},
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{BlockedConfig, RunError, RunPassOptions, WakeupBatch, WakeupDispatcher, WakeupOutcome},
};
use agent_supervisor_store::session_events::SessionEventConfig;
use serde_json::{Value, json};

use super::{github_issues_adapter, trusted_policy};

pub(super) struct OkCodexbar;

impl CodexbarRunner for OkCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("fixture unavailable".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../../tests/fixtures/codexbar/codex_usage_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../../tests/fixtures/codexbar/codex_guard_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }
}

#[derive(Default)]
pub(super) struct RecordingLegacyDispatcher {
    pub batches: RefCell<Vec<WakeupBatch>>,
}

impl WakeupDispatcher for RecordingLegacyDispatcher {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.batches.borrow_mut().push(batch.clone());
        Ok(WakeupOutcome::Sent)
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
        incidents: None,
        self_update: None,
        policy: wakeup,
        blocked_config: BlockedConfig::default(),
        blocked_scope: None,
        budget_policy: None,
        session_events: SessionEventConfig::default(),
    }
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
    let mut fixture: Value = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/github_graphql_complete.json"
    ))?;
    let empty = json!({"nodes":[],"pageInfo":{"hasNextPage":false}});
    *fixture
        .pointer_mut("/data/r0/nameWithOwner")
        .ok_or("repo")? = json!(repo);
    fixture
        .get_mut("data")
        .ok_or("data")?
        .as_object_mut()
        .ok_or("data")?
        .retain(|key, _| key == "r0" || key == "rateLimit");
    let pr_node = json!({
        "id": format!("pr-{pr_number}"),
        "number": pr_number,
        "title": format!("Fix #{pr_issue_number}"),
        "state": state,
        "isDraft": false,
        "headRefName": format!("issue-{pr_issue_number}-workflow"),
        "baseRefName": "main",
        "headRefOid": head_sha,
        "updatedAt": "2026-12-28T10:02:00Z",
        "author": {"login": "work-bot"},
        "reviews": empty,
        "reviewRequests": empty,
        "comments": empty,
        "reviewThreads": empty,
        "commits": {"nodes": [{"commit": {"oid": head_sha, "statusCheckRollup": null}}]}
    });
    *fixture
        .pointer_mut("/data/r0/pullRequests")
        .ok_or("pull requests")? = json!({
        "nodes": [pr_node],
        "pageInfo": {"hasNextPage": false}
    });
    let nodes: Vec<Value> = numbers
        .iter()
        .map(|number| {
            let linked = if *number == pr_issue_number {
                json!({
                    "nodes": [{
                        "number": pr_number,
                        "state": state,
                        "repository": {"nameWithOwner": repo}
                    }],
                    "pageInfo": {"hasNextPage": false}
                })
            } else {
                empty.clone()
            };
            json!({
                "id": format!("work-item-{number}"),
                "number": number,
                "title": format!("Implement issue {number}"),
                "state": "OPEN",
                "body": "Task body",
                "createdAt": "2026-12-28T09:00:00Z",
                "updatedAt": "2026-12-28T10:00:00Z",
                "author": {"login": "work-bot"},
                "assignees": {"nodes": [{"login": "work-bot"}], "pageInfo": {"hasNextPage": false}},
                "labels": empty,
                "projectItems": empty,
                "issueFieldValues": empty,
                "blockedBy": empty,
                "closedByPullRequestsReferences": linked,
                "comments": empty
            })
        })
        .collect();
    *fixture.pointer_mut("/data/r0/issues").ok_or("issues")? = json!({
        "nodes": nodes,
        "pageInfo": {"hasNextPage": false}
    });
    Ok(parse_graphql_response(
        &[GithubRepo::parse(repo)?],
        &RawGraphqlResponse {
            status_code: 200,
            body: fixture.to_string(),
        },
        collected_at,
    )?)
}
