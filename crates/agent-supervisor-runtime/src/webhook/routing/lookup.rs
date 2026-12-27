use std::collections::BTreeSet;

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, EventId, HerdrId, RepositoryId, TicketKey, Tracker,
};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::store::{DecisionId, DecisionRecord, MachineState};

use super::{WebhookRoutingConfig, worktrees::matching_worktree_contexts};

#[derive(Debug, Default)]
pub(super) struct ContextLookup {
    pub contexts: BTreeSet<String>,
    pub unmatched_repositories: BTreeSet<String>,
    pub unknown_contexts: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RepoLookup {
    Forge(WorkflowForge, String),
    AnyForge(String),
}

impl RepoLookup {
    pub(super) fn repository(&self) -> &str {
        match self {
            Self::Forge(_, repo) | Self::AnyForge(repo) => repo,
        }
    }
}

pub(super) fn collect_decision_contexts(
    routing: &WebhookRoutingConfig,
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    worktrees: &[ActiveWorktree],
) -> ContextLookup {
    let mut result = ContextLookup::default();
    if let Some(origin) = decision.origin_context() {
        record_context_name(routing, origin.as_str(), &mut result);
    }

    let mut repositories = BTreeSet::new();
    let mut herdr_terminals = BTreeSet::new();

    for event in decision.event_ids() {
        match event {
            EventId::PullRequestHead { pr, .. }
            | EventId::CiRun { pr, .. }
            | EventId::Review { pr, .. }
            | EventId::Comment { pr, .. }
            | EventId::Task { pr, .. } => {
                if let Ok(forge) = WorkflowForge::try_from(pr.forge()) {
                    repositories.insert(RepoLookup::Forge(forge, pr.repository().to_string()));
                }
            }
            EventId::Ticket {
                tracker, ticket_id, ..
            }
            | EventId::TicketComment {
                tracker, ticket_id, ..
            } => {
                collect_ticket_lookups(routing, *tracker, ticket_id, state, &mut repositories);
            }
            EventId::Herdr { terminal_id, .. } => {
                herdr_terminals.insert(terminal_id.clone());
                collect_herdr_terminal_evidence(
                    routing,
                    terminal_id,
                    state,
                    herdr,
                    worktrees,
                    &mut repositories,
                    &mut result,
                );
            }
        }
    }

    collect_execution_evidence(routing, decision, state, &mut repositories, &mut result);

    if let Some(human) = decision.human_context() {
        collect_work_id_lookups(routing, human.work_id.as_str(), &mut repositories);
    }

    collect_related_decision_evidence(
        routing,
        decision,
        &herdr_terminals,
        state,
        &mut repositories,
        &mut result,
    );

    for lookup in repositories {
        match_repository_contexts(routing, &lookup, &mut result);
    }

    result
}

pub(super) fn match_repository_contexts(
    routing: &WebhookRoutingConfig,
    lookup: &RepoLookup,
    result: &mut ContextLookup,
) {
    let mut matched_any = false;
    for (context, forges) in &routing.contexts {
        let matched = match lookup {
            RepoLookup::Forge(forge, repository) => forges
                .get(forge)
                .is_some_and(|scope| scope.repos.iter().any(|repo| repo == repository)),
            RepoLookup::AnyForge(repository) => forges
                .values()
                .any(|scope| scope.repos.iter().any(|repo| repo == repository)),
        };
        if matched {
            matched_any = true;
            result.contexts.insert(context.clone());
        }
    }
    if !matched_any {
        result
            .unmatched_repositories
            .insert(lookup.repository().to_owned());
    }
}

fn record_context_name(routing: &WebhookRoutingConfig, name: &str, result: &mut ContextLookup) {
    if routing.is_declared_context(name) {
        result.contexts.insert(name.to_owned());
    } else {
        result.unknown_contexts.insert(name.to_owned());
    }
}

fn collect_ticket_lookups(
    routing: &WebhookRoutingConfig,
    tracker: Tracker,
    ticket_id: &agent_supervisor_domain::ExternalId,
    state: &MachineState,
    repositories: &mut BTreeSet<RepoLookup>,
) {
    let live_ticket = state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .find(|ticket| ticket.tracker() == tracker && ticket.id() == ticket_id);

    if let Some(ticket) = live_ticket {
        for raw_pr in &ticket.scheduling().linked_pull_requests {
            if let Some((forge, repo)) = parse_work_repository(raw_pr) {
                repositories.insert(RepoLookup::Forge(forge, repo));
            }
        }
        for pr in &ticket.scheduling().unresolved_pull_requests {
            if let Ok(forge) = WorkflowForge::try_from(pr.forge()) {
                repositories.insert(RepoLookup::Forge(forge, pr.repository().to_string()));
            }
        }
    }

    let ticket_key = live_ticket
        .map(|ticket| ticket.key().clone())
        .or_else(|| ticket_key_from_memory(tracker, ticket_id, state));

    let Some(key) = ticket_key else {
        return;
    };

    match tracker {
        Tracker::GithubIssues => {
            if let Some(repo) = parse_issue_repository(key.as_str()) {
                repositories.insert(RepoLookup::Forge(WorkflowForge::Github, repo));
            }
        }
        Tracker::Linear => {
            collect_linear_key_lookups(routing, key.as_str(), repositories);
        }
        Tracker::GitlabIssues => {}
    }
}

fn ticket_key_from_memory(
    tracker: Tracker,
    ticket_id: &agent_supervisor_domain::ExternalId,
    state: &MachineState,
) -> Option<TicketKey> {
    let adapter_id = match tracker {
        Tracker::GithubIssues => AdapterId::Github,
        Tracker::Linear => AdapterId::Linear,
        Tracker::GitlabIssues => AdapterId::Gitlab,
    };
    let memory = state.adapter_memory(adapter_id)?;
    memory.events.iter().find_map(|(event, key)| match event {
        EventId::Ticket {
            tracker: mem_tracker,
            ticket_id: mem_id,
            ..
        }
        | EventId::TicketComment {
            tracker: mem_tracker,
            ticket_id: mem_id,
            ..
        } if *mem_tracker == tracker && mem_id == ticket_id => key.clone(),
        EventId::PullRequestHead { .. }
        | EventId::CiRun { .. }
        | EventId::Review { .. }
        | EventId::Comment { .. }
        | EventId::Task { .. }
        | EventId::Ticket { .. }
        | EventId::TicketComment { .. }
        | EventId::Herdr { .. } => None,
    })
}

fn collect_herdr_terminal_evidence(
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
        let mut agent_found_repo = false;
        if let Some(key) = agent.issue_key() {
            let mut local = BTreeSet::new();
            collect_work_id_lookups(routing, key.as_str(), &mut local);
            if !local.is_empty() {
                agent_found_repo = true;
                repositories.extend(local);
            }
        }
        if !agent_found_repo && let Some(repo) = agent.repository() {
            repositories.insert(RepoLookup::AnyForge(repo.to_string()));
            agent_found_repo = true;
        }
        if let Some(worktree) = worktrees
            .iter()
            .find(|entry| entry.workspace_id == *agent.workspace_id())
        {
            if !agent_found_repo {
                if let Some(repo) = &worktree.repository {
                    repositories.insert(RepoLookup::AnyForge(repo.to_string()));
                    agent_found_repo = true;
                } else if let Some(key) = &worktree.issue_key {
                    let mut local = BTreeSet::new();
                    collect_work_id_lookups(routing, key.as_str(), &mut local);
                    if !local.is_empty() {
                        agent_found_repo = true;
                        repositories.extend(local);
                    }
                }
            }
            if !agent_found_repo {
                for context in matching_worktree_contexts(routing, worktree) {
                    result.contexts.insert(context);
                }
            }
        }
    }

    for (work_id, execution) in &state.planning().executions {
        if execution.terminal_id == terminal_id.as_str() {
            collect_work_id_lookups(routing, work_id, repositories);
            if let Ok(origin_id) = DecisionId::parse(&execution.decision_id)
                && let Some(origin) = state.find_decision(&origin_id)
                && let Some(ctx) = origin.origin_context()
            {
                record_context_name(routing, ctx.as_str(), result);
            }
        }
    }

    if let Some(cleanup) = state.planning().session_cleanups.get(terminal_id.as_str()) {
        if let Some(launch) = &cleanup.launch
            && let Ok(forge) = WorkflowForge::try_from(launch.forge)
        {
            repositories.insert(RepoLookup::Forge(forge, launch.repository.to_string()));
        } else {
            collect_work_id_lookups(routing, &cleanup.work_id, repositories);
        }
    }

    for observation in state.planning().session_events.sessions.values() {
        if observation.terminal_id.as_ref() == Some(terminal_id)
            && let Some(work_id) = observation.work_id.as_deref()
        {
            collect_work_id_lookups(routing, work_id, repositories);
        }
    }
}

fn collect_execution_evidence(
    routing: &WebhookRoutingConfig,
    decision: &DecisionRecord,
    state: &MachineState,
    repositories: &mut BTreeSet<RepoLookup>,
    result: &mut ContextLookup,
) {
    for (work_id, execution) in &state.planning().executions {
        let matches_execution = execution.decision_id == decision.id().as_str()
            || crate::run::dispatch::matches_finished_without_pr_alert(
                state, work_id, execution, decision,
            )
            || crate::run::dispatch::matches_start_unverified_alert(
                state, work_id, execution, decision,
            );
        if matches_execution {
            collect_work_id_lookups(routing, work_id, repositories);
            if let Ok(origin_id) = DecisionId::parse(&execution.decision_id)
                && let Some(origin) = state.find_decision(&origin_id)
                && let Some(ctx) = origin.origin_context()
            {
                record_context_name(routing, ctx.as_str(), result);
            }
        }
    }
}

fn collect_related_decision_evidence(
    routing: &WebhookRoutingConfig,
    decision: &DecisionRecord,
    herdr_terminals: &BTreeSet<HerdrId>,
    state: &MachineState,
    repositories: &mut BTreeSet<RepoLookup>,
    result: &mut ContextLookup,
) {
    for other in state.decisions().iter().chain(state.history()) {
        if other.id() == decision.id() {
            continue;
        }
        let shares_event = other
            .event_ids()
            .iter()
            .any(|event| decision.event_ids().contains(event));
        let shares_terminal = !herdr_terminals.is_empty()
            && other.event_ids().iter().any(|event| {
                matches!(
                    event,
                    EventId::Herdr { terminal_id, .. } if herdr_terminals.contains(terminal_id)
                )
            });
        if !shares_event && !shares_terminal {
            continue;
        }
        if let Some(ctx) = other.origin_context() {
            record_context_name(routing, ctx.as_str(), result);
        }
        if let Some(human) = other.human_context() {
            collect_work_id_lookups(routing, human.work_id.as_str(), repositories);
        }
    }
}

fn collect_work_id_lookups(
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
        for repo in targets {
            repositories.insert(RepoLookup::AnyForge(repo.as_str().to_owned()));
        }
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
