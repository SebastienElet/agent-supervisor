use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use agent_supervisor_domain::{
    AdapterResult, CoordinatorId, EventId, ExternalId, Forge, RepositoryId, Ticket, Timestamp,
    Tracker,
    lifecycle::{PullRequestLifecycle, Repository, TicketIdentity, WorkItemCommand},
};
use agent_supervisor_store::store::{DecisionRecord, MachineState, RunMode};
use serde::{Deserialize, Serialize};

use crate::{
    plan::PlanPolicy,
    run::dispatch::{DEFAULT_COMPLETION_CONFIRM_SECS, DispatchConfig},
};

use crate::lifecycle::{
    observe::{CheckoutInspector, github_work_item_id},
    ports::LifecycleExecutionPort,
};

pub struct GithubLifecycleRuntime<'a> {
    pub checkout_inspector: Option<&'a dyn CheckoutInspector>,
    pub execution_port: Option<&'a dyn LifecycleExecutionPort>,
    pub repo_checkouts: BTreeMap<RepositoryId, PathBuf>,
    pub owner: Option<CoordinatorId>,
    pub completion_confirm_secs: u64,
    pub allow_external_effects: bool,
    pub command_timeout: Duration,
}

impl Default for GithubLifecycleRuntime<'_> {
    fn default() -> Self {
        Self {
            checkout_inspector: None,
            execution_port: None,
            repo_checkouts: BTreeMap::new(),
            owner: None,
            completion_confirm_secs: u64::from(DEFAULT_COMPLETION_CONFIRM_SECS),
            allow_external_effects: true,
            command_timeout: Duration::from_secs(15),
        }
    }
}

impl GithubLifecycleRuntime<'static> {
    #[must_use]
    pub fn from_dispatch_config(
        dispatch: Option<&DispatchConfig>,
        mode: RunMode,
        observation_only: bool,
        timeout_secs: u64,
    ) -> Self {
        let repo_checkouts = dispatch
            .map(|cfg| {
                cfg.repositories
                    .iter()
                    .map(|(repo, entry)| (repo.clone(), entry.checkout.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let completion_confirm_secs = dispatch.map_or_else(
            || u64::from(DEFAULT_COMPLETION_CONFIRM_SECS),
            |cfg| u64::from(cfg.completion_confirm_secs.get()),
        );
        Self {
            repo_checkouts,
            completion_confirm_secs,
            allow_external_effects: mode == RunMode::Live && !observation_only,
            command_timeout: Duration::from_secs(timeout_secs),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PilotItemOutcome {
    pub work_item_id: String,
    pub work_key: String,
    pub repository: RepositoryId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<WorkItemCommand>,
    pub external_effect_attempted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GithubLifecyclePilotReport {
    pub repositories: Vec<RepositoryId>,
    pub dry_run: bool,
    pub evaluated_items: usize,
    pub reconciled_items: usize,
    pub failed_items: usize,
    pub external_effects_attempted: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<PilotItemOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GithubLifecyclePilotHistory {
    pub total_passes: u64,
    pub total_reconciled_items: u64,
    pub total_failed_items: u64,
    pub total_external_effects: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass: Option<GithubLifecyclePilotReport>,
}

impl GithubLifecyclePilotHistory {
    pub(in crate::lifecycle) fn record_pass(
        &mut self,
        at: &Timestamp,
        report: &GithubLifecyclePilotReport,
    ) {
        self.total_passes = self.total_passes.saturating_add(1);
        self.total_reconciled_items = self
            .total_reconciled_items
            .saturating_add(report.reconciled_items as u64);
        self.total_failed_items = self
            .total_failed_items
            .saturating_add(report.failed_items as u64);
        self.total_external_effects = self
            .total_external_effects
            .saturating_add(report.external_effects_attempted as u64);
        self.last_pass_at = Some(at.clone());
        self.last_pass = Some(report.clone());
    }
}

fn lifecycle_blocks_legacy_rollback(
    state: &MachineState,
    repo: &RepositoryId,
    ticket_id: &ExternalId,
) -> bool {
    let repo_ref = Repository::new(Forge::Github, repo.clone());
    let identity = TicketIdentity::new(Tracker::GithubIssues, ticket_id.clone());
    state
        .lifecycles()
        .latest_for_ticket(&repo_ref, &identity)
        .is_some_and(|entry| {
            entry.lifecycle.last_fencing_token().is_some()
                && (entry.lifecycle.consumes_capacity()
                    || matches!(
                        entry.lifecycle.pull_request(),
                        PullRequestLifecycle::Open { .. }
                            | PullRequestLifecycle::MergedInEpoch { .. }
                    ))
        })
}

fn lifecycle_blocks_herdr_rollback(state: &MachineState, terminal_id: &str) -> bool {
    state.lifecycles().items().values().any(|entry| {
        entry.lifecycle.last_fencing_token().is_some()
            && entry.lifecycle.consumes_capacity()
            && entry
                .lifecycle
                .session()
                .terminal_id()
                .is_some_and(|tid| tid.as_str() == terminal_id)
    })
}

#[must_use]
pub(crate) fn legacy_ticket_excluded_by_lifecycle(
    state: &MachineState,
    ticket: &Ticket,
    policy: &PlanPolicy,
) -> bool {
    if ticket.tracker() != Tracker::GithubIssues {
        return false;
    }
    let Some(id) = github_work_item_id(ticket, state.lifecycles()) else {
        return false;
    };
    policy.is_github_pilot(id.repository().id())
        || lifecycle_blocks_legacy_rollback(state, id.repository().id(), id.ticket().id())
}

#[must_use]
pub(crate) fn legacy_decision_excluded_by_pilot(
    decision: &DecisionRecord,
    state: &MachineState,
    policy: &PlanPolicy,
) -> bool {
    decision.event_ids().iter().any(|event| match event {
        EventId::Ticket {
            tracker: Tracker::GithubIssues,
            ticket_id,
            ..
        }
        | EventId::TicketComment {
            tracker: Tracker::GithubIssues,
            ticket_id,
            ..
        } => {
            let matched_ticket = state
                .adapters()
                .values()
                .flat_map(AdapterResult::tickets)
                .find(|ticket| {
                    ticket.tracker() == Tracker::GithubIssues && ticket.id() == ticket_id
                });
            if let Some(ticket) = matched_ticket {
                return legacy_ticket_excluded_by_lifecycle(state, ticket, policy);
            }
            decision
                .human_context()
                .and_then(|ctx| ctx.work_id.as_str().rsplit_once('#'))
                .and_then(|(repo_raw, number_raw)| {
                    let repo = RepositoryId::parse(repo_raw).ok()?;
                    let number = ExternalId::parse(number_raw).ok()?;
                    Some((repo, number))
                })
                .is_some_and(|(repo, number)| {
                    policy.is_github_pilot(&repo)
                        || lifecycle_blocks_legacy_rollback(state, &repo, &number)
                })
        }
        EventId::Herdr { terminal_id, .. } => {
            let tid = terminal_id.as_str();
            let pilot_repo = state
                .planning()
                .executions
                .iter()
                .find(|(_, exec)| exec.terminal_id == tid)
                .and_then(|(work_id, _)| crate::run::parse_work_repository(work_id))
                .or_else(|| {
                    decision
                        .human_context()
                        .and_then(|ctx| crate::run::parse_work_repository(ctx.work_id.as_str()))
                })
                .is_some_and(|repo| policy.is_github_pilot(&repo));
            pilot_repo || lifecycle_blocks_herdr_rollback(state, tid)
        }
        EventId::Ticket { .. }
        | EventId::TicketComment { .. }
        | EventId::PullRequestHead { .. }
        | EventId::CiRun { .. }
        | EventId::Review { .. }
        | EventId::Comment { .. }
        | EventId::Task { .. } => false,
    })
}

#[must_use]
pub(crate) fn legacy_cleanup_excluded_by_pilot(work_id: &str, policy: &PlanPolicy) -> bool {
    if !policy.has_github_pilot_repos() || work_id.starts_with("pr:") {
        return false;
    }
    crate::run::parse_work_repository(work_id).is_some_and(|repo| policy.is_github_pilot(&repo))
}
