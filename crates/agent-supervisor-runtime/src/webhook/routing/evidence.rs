use std::collections::BTreeSet;

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, ExternalId, HerdrId, RepositoryId, TicketKey, Tracker,
};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::store::MachineState;

use super::{
    WebhookRoutingConfig,
    lookup::{ContextLookup, RepoLookup, record_execution_evidence},
    worktrees::matching_worktree_contexts,
};

pub(super) fn collect_ticket_lookups(
    routing: &WebhookRoutingConfig,
    tracker: Tracker,
    ticket_id: &ExternalId,
    state: &MachineState,
    repositories: &mut BTreeSet<RepoLookup>,
) {
    let live_ticket = state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .find(|ticket| ticket.tracker() == tracker && ticket.id() == ticket_id);

    if let Some(ticket) = live_ticket {
        repositories.extend(
            ticket
                .scheduling()
                .linked_pull_requests
                .iter()
                .filter_map(|raw_pr| parse_work_repository(raw_pr))
                .map(|(forge, repo)| RepoLookup::Forge(forge, repo)),
        );
        repositories.extend(
            ticket
                .scheduling()
                .unresolved_pull_requests
                .iter()
                .filter_map(|pr| {
                    WorkflowForge::try_from(pr.forge())
                        .ok()
                        .map(|forge| RepoLookup::Forge(forge, pr.repository().to_string()))
                }),
        );
    }

    let Some(key) = live_ticket
        .map(|ticket| ticket.key().clone())
        .or_else(|| ticket_key_from_memory(tracker, ticket_id, state))
    else {
        return;
    };

    match tracker {
        Tracker::GithubIssues => {
            repositories.extend(
                parse_issue_repository(key.as_str())
                    .map(|repo| RepoLookup::Forge(WorkflowForge::Github, repo)),
            );
        }
        Tracker::Linear => {
            collect_linear_key_lookups(routing, key.as_str(), repositories);
        }
        Tracker::GitlabIssues => {}
    }
}

fn ticket_key_from_memory(
    tracker: Tracker,
    ticket_id: &ExternalId,
    state: &MachineState,
) -> Option<TicketKey> {
    let adapter_id = match tracker {
        Tracker::GithubIssues => AdapterId::Github,
        Tracker::Linear => AdapterId::Linear,
        Tracker::GitlabIssues => AdapterId::Gitlab,
    };
    let memory = state.adapter_memory(adapter_id)?;
    memory.events.iter().find_map(|(event, key)| {
        event
            .ticket()
            .filter(|(mem_tracker, mem_id)| *mem_tracker == tracker && *mem_id == ticket_id)
            .and_then(|_| key.clone())
    })
}

pub(super) fn collect_herdr_terminal_evidence(
    routing: &WebhookRoutingConfig,
    terminal_id: &HerdrId,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    worktrees: &[ActiveWorktree],
    repositories: &mut BTreeSet<RepoLookup>,
    result: &mut ContextLookup,
) {
    if let Some(agent) = herdr
        .agents()
        .iter()
        .find(|agent| agent.terminal_id() == terminal_id)
    {
        collect_agent_evidence(routing, agent, worktrees, repositories, result);
    }

    for (work_id, execution) in &state.planning().executions {
        if execution.terminal_id == terminal_id.as_str() {
            record_execution_evidence(routing, work_id, execution, state, repositories, result);
        }
    }

    let Some(cleanup) = state.planning().session_cleanups.get(terminal_id.as_str()) else {
        return;
    };
    if let Some(launch) = &cleanup.launch
        && let Ok(forge) = WorkflowForge::try_from(launch.forge)
    {
        repositories.insert(RepoLookup::Forge(forge, launch.repository.to_string()));
    } else {
        collect_work_id_lookups(routing, &cleanup.work_id, repositories);
    }
}

fn collect_agent_evidence(
    routing: &WebhookRoutingConfig,
    agent: &agent_supervisor_process::herdr::AgentSnapshot,
    worktrees: &[ActiveWorktree],
    repositories: &mut BTreeSet<RepoLookup>,
    result: &mut ContextLookup,
) {
    if let Some(key) = agent.issue_key()
        && try_collect_work_id(routing, key.as_str(), repositories)
    {
        return;
    }
    if let Some(repo) = agent.repository() {
        repositories.insert(RepoLookup::AnyForge(repo.to_string()));
        return;
    }
    let Some(worktree) = worktrees
        .iter()
        .find(|entry| entry.workspace_id == *agent.workspace_id())
    else {
        return;
    };
    if let Some(repo) = &worktree.repository {
        repositories.insert(RepoLookup::AnyForge(repo.to_string()));
        return;
    }
    if let Some(key) = &worktree.issue_key
        && try_collect_work_id(routing, key.as_str(), repositories)
    {
        return;
    }
    result
        .contexts
        .extend(matching_worktree_contexts(routing, worktree));
}

fn try_collect_work_id(
    routing: &WebhookRoutingConfig,
    work_id: &str,
    repositories: &mut BTreeSet<RepoLookup>,
) -> bool {
    let mut local = BTreeSet::new();
    collect_work_id_lookups(routing, work_id, &mut local);
    if local.is_empty() {
        return false;
    }
    repositories.extend(local);
    true
}

pub(super) fn collect_work_id_lookups(
    routing: &WebhookRoutingConfig,
    work_id: &str,
    repositories: &mut BTreeSet<RepoLookup>,
) {
    if let Some((forge, repo)) = parse_work_repository(work_id) {
        repositories.insert(RepoLookup::Forge(forge, repo));
    } else {
        collect_linear_key_lookups(routing, work_id, repositories);
    }
}

fn collect_linear_key_lookups(
    routing: &WebhookRoutingConfig,
    key: &str,
    repositories: &mut BTreeSet<RepoLookup>,
) {
    if let Some(targets) = routing.linear_targets.get(key) {
        repositories.extend(
            targets
                .iter()
                .map(|repo| RepoLookup::AnyForge(repo.as_str().to_owned())),
        );
        return;
    }
    if let Some(team) = linear_team_prefix(key)
        && let Some(repo) = routing.linear_team_targets.get(team)
    {
        repositories.insert(RepoLookup::AnyForge(repo.as_str().to_owned()));
    }
}

fn linear_team_prefix(work_id: &str) -> Option<&str> {
    let (team, number) = work_id.rsplit_once('-')?;
    if team.is_empty() || number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(team)
}

fn parse_issue_repository(key: &str) -> Option<String> {
    let (repo, _) = key.rsplit_once('#')?;
    if repo.contains(':') || repo.split('/').count() != 2 {
        return None;
    }
    RepositoryId::parse(repo).ok()?;
    Some(repo.to_owned())
}

fn parse_work_repository(work_id: &str) -> Option<(WorkflowForge, String)> {
    let normalized = work_id.strip_prefix("pr:").unwrap_or(work_id);
    if let Some((prefix, rest)) = normalized.split_once(':') {
        let forge = match prefix {
            "github" | "github_issues" => WorkflowForge::Github,
            "bitbucket" => WorkflowForge::Bitbucket,
            _ => return None,
        };
        return parse_issue_repository(rest).map(|repo| (forge, repo));
    }
    parse_issue_repository(normalized).map(|repo| (WorkflowForge::Github, repo))
}
