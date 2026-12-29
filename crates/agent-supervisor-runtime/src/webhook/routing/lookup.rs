use std::collections::BTreeSet;

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{EventId, EventSubject, HerdrId};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::store::{DecisionId, DecisionRecord, MachineState};

use super::{
    WebhookRoutingConfig,
    evidence::{collect_herdr_terminal_evidence, collect_ticket_lookups, collect_work_id_lookups},
};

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
        match event.subject() {
            EventSubject::PullRequest(pr) => {
                if let Ok(forge) = WorkflowForge::try_from(pr.forge()) {
                    repositories.insert(RepoLookup::Forge(forge, pr.repository().to_string()));
                }
            }
            EventSubject::Ticket { tracker, ticket_id } => {
                collect_ticket_lookups(routing, tracker, ticket_id, state, &mut repositories);
            }
            EventSubject::Herdr { terminal_id, .. } => {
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
            record_execution_evidence(routing, work_id, execution, state, repositories, result);
        }
    }
}

pub(super) fn record_execution_evidence(
    routing: &WebhookRoutingConfig,
    work_id: &str,
    execution: &agent_supervisor_store::planning::Execution,
    state: &MachineState,
    repositories: &mut BTreeSet<RepoLookup>,
    result: &mut ContextLookup,
) {
    collect_work_id_lookups(routing, work_id, repositories);
    if let Ok(origin_id) = DecisionId::parse(&execution.decision_id)
        && let Some(origin) = state.find_decision(&origin_id)
        && let Some(ctx) = origin.origin_context()
    {
        record_context_name(routing, ctx.as_str(), result);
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
