use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

use agent_supervisor_config::{
    SourceContexts, WebhookDestinationConfig, WorkflowConfig, WorkflowForge,
};
use agent_supervisor_domain::{AdapterResult, EventId, Tracker};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::store::{DecisionRecord, MachineState, RunMode};
use agent_supervisor_webhook::{
    CurlWebhookTransport, WebhookDelivery, WebhookError, WebhookTransport, WebhookWakeupDispatcher,
};

use super::resolve::{
    missing_destination_hint, read_env_utf8, resolve_default_webhook, resolve_named_destination,
};
use crate::run::{RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum WebhookRouteTarget {
    Legacy,
    Named {
        context: String,
        destination: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebhookRoutingConfig {
    pub default_webhook: Option<WebhookDestinationConfig>,
    pub config_dir: Option<PathBuf>,
    pub workflow_config_dir: Option<PathBuf>,
    pub destinations: BTreeMap<String, WebhookDestinationConfig>,
    pub context_destinations: BTreeMap<String, String>,
    pub contexts: SourceContexts,
    pub active_context: Option<String>,
}

impl WebhookRoutingConfig {
    #[must_use]
    pub fn from_workflow_config(config: &WorkflowConfig, active_context: Option<String>) -> Self {
        Self {
            default_webhook: None,
            config_dir: None,
            workflow_config_dir: None,
            destinations: config.webhooks().clone(),
            context_destinations: config.context_webhooks(),
            contexts: config.source_contexts().clone(),
            active_context,
        }
    }

    #[must_use]
    pub fn with_workflow_config_dir(mut self, dir: PathBuf) -> Self {
        self.workflow_config_dir = Some(dir);
        self
    }

    /// Resolves the webhook destination for a decision using the declared context catalog.
    ///
    /// Returns [`WebhookRouteTarget::Legacy`] when no per-context destination is configured or
    /// when the decision's matching context has no bound destination. Fails closed when a decision
    /// matches multiple distinct destinations.
    ///
    /// # Errors
    /// Returns [`RunError::WakeupDispatch`] if the decision matches conflicting destinations.
    pub fn resolve_decision_target(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        herdr: &HerdrSnapshot,
    ) -> Result<WebhookRouteTarget, RunError> {
        if self.context_destinations.is_empty() {
            return Ok(WebhookRouteTarget::Legacy);
        }

        let mut targets = BTreeSet::new();
        for lookup in decision_repositories(decision, state, herdr) {
            for (context, forges) in &self.contexts {
                let matched = match &lookup {
                    RepoLookup::Forge(forge, repository) => forges
                        .get(forge)
                        .is_some_and(|scope| scope.repos.iter().any(|repo| repo == repository)),
                    RepoLookup::AnyForge(repository) => forges
                        .values()
                        .any(|scope| scope.repos.iter().any(|repo| repo == repository)),
                };
                if matched {
                    targets.insert(self.target_for_context(context));
                }
            }
        }

        let mut iter = targets.into_iter();
        match (iter.next(), iter.next()) {
            (None, _) => Ok(self
                .active_context
                .as_deref()
                .map_or(WebhookRouteTarget::Legacy, |context| {
                    self.target_for_context(context)
                })),
            (Some(only), None) => Ok(only),
            (Some(first), Some(second)) => Err(RunError::WakeupDispatch {
                message: format!(
                    "ambiguous webhook destination for decision {}: matches both {} and {}",
                    decision.id(),
                    describe_target(&first),
                    describe_target(&second)
                ),
            }),
        }
    }

    fn target_for_context(&self, context: &str) -> WebhookRouteTarget {
        self.context_destinations
            .get(context)
            .map_or(WebhookRouteTarget::Legacy, |destination| {
                WebhookRouteTarget::Named {
                    context: context.to_owned(),
                    destination: destination.clone(),
                }
            })
    }
}

fn describe_target(target: &WebhookRouteTarget) -> String {
    match target {
        WebhookRouteTarget::Legacy => "default webhook".to_owned(),
        WebhookRouteTarget::Named {
            context,
            destination,
        } => format!("context `{context}` -> `{destination}`"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RepoLookup {
    Forge(WorkflowForge, String),
    AnyForge(String),
}

fn decision_repositories(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
) -> BTreeSet<RepoLookup> {
    let mut repositories = BTreeSet::new();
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
                if *tracker == Tracker::GithubIssues
                    && let Some(repo) = state
                        .adapters()
                        .values()
                        .flat_map(AdapterResult::tickets)
                        .find(|ticket| ticket.tracker() == *tracker && ticket.id() == ticket_id)
                        .and_then(|ticket| parse_issue_repository(ticket.key().as_str()))
                {
                    repositories.insert(RepoLookup::Forge(WorkflowForge::Github, repo));
                }
            }
            EventId::Herdr { terminal_id, .. } => {
                if let Some(agent) = herdr
                    .agents()
                    .iter()
                    .find(|agent| agent.terminal_id() == terminal_id)
                {
                    if let Some(repo) = agent
                        .issue_key()
                        .and_then(|key| parse_issue_repository(key.as_str()))
                    {
                        repositories.insert(RepoLookup::Forge(WorkflowForge::Github, repo));
                    } else if let Some(repo) = agent.repository() {
                        repositories.insert(RepoLookup::AnyForge(repo.to_string()));
                    }
                } else if let Some((forge, repo)) = state
                    .planning()
                    .executions
                    .iter()
                    .find(|(_, execution)| execution.terminal_id == terminal_id.as_str())
                    .and_then(|(work_id, _)| parse_work_repository(work_id))
                {
                    repositories.insert(RepoLookup::Forge(forge, repo));
                }
            }
        }
    }
    if repositories.is_empty() {
        for (work_id, execution) in &state.planning().executions {
            let matches_execution = execution.decision_id == decision.id().as_str()
                || crate::run::dispatch::matches_finished_without_pr_alert(
                    state, work_id, execution, decision,
                )
                || crate::run::dispatch::matches_start_unverified_alert(
                    state, work_id, execution, decision,
                );
            if matches_execution && let Some((forge, repo)) = parse_work_repository(work_id) {
                repositories.insert(RepoLookup::Forge(forge, repo));
            }
        }
    }
    repositories
}

fn parse_issue_repository(key: &str) -> Option<String> {
    let (repo, _) = key.rsplit_once('#')?;
    (!repo.is_empty()).then(|| repo.to_owned())
}

fn parse_work_repository(work_id: &str) -> Option<(WorkflowForge, String)> {
    if let Some(rest) = work_id.strip_prefix("pr:") {
        let (forge_raw, rest) = rest.split_once(':')?;
        let (repo, _) = rest.rsplit_once('#')?;
        let forge = match forge_raw {
            "github" => WorkflowForge::Github,
            "bitbucket" => WorkflowForge::Bitbucket,
            _ => return None,
        };
        return (!repo.is_empty()).then(|| (forge, repo.to_owned()));
    }
    parse_issue_repository(work_id).map(|repo| (WorkflowForge::Github, repo))
}

#[derive(Debug, Clone)]
pub struct RoutedWebhookDispatcher<T: WebhookTransport> {
    routing: WebhookRoutingConfig,
    legacy: Option<WebhookWakeupDispatcher<T>>,
    destinations: BTreeMap<String, WebhookWakeupDispatcher<T>>,
}

impl<T: WebhookTransport> RoutedWebhookDispatcher<T> {
    #[must_use]
    pub const fn new(
        routing: WebhookRoutingConfig,
        legacy: Option<WebhookWakeupDispatcher<T>>,
        destinations: BTreeMap<String, WebhookWakeupDispatcher<T>>,
    ) -> Self {
        Self {
            routing,
            legacy,
            destinations,
        }
    }
}

impl RoutedWebhookDispatcher<CurlWebhookTransport> {
    /// Resolves default and per-destination webhook dispatchers from TOML configuration and
    /// process environment variables.
    ///
    /// In [`RunMode::DryRun`], returns an inert dispatcher without inspecting environment
    /// variables or secret files. In [`RunMode::Live`], environment variables override TOML
    /// `[webhook]` fields and partial or invalid configuration fails closed.
    ///
    /// # Errors
    /// Returns [`WebhookError`] on partial or invalid webhook configuration or secret-file checks.
    pub fn from_env_for_mode(
        mode: RunMode,
        timeout: Duration,
        routing: WebhookRoutingConfig,
    ) -> Result<Self, WebhookError> {
        Self::from_lookup_for_mode(mode, timeout, routing, &mut read_env_utf8)
    }

    /// Resolves default and per-destination webhook dispatchers using an explicit environment
    /// reader.
    ///
    /// # Errors
    /// Returns [`WebhookError`] on partial or invalid webhook configuration or secret-file checks.
    pub fn from_env_for_mode_with<F>(
        mode: RunMode,
        timeout: Duration,
        routing: WebhookRoutingConfig,
        mut lookup: F,
    ) -> Result<Self, WebhookError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        Self::from_lookup_for_mode(mode, timeout, routing, &mut |key, _field| Ok(lookup(key)))
    }

    fn from_lookup_for_mode<F>(
        mode: RunMode,
        timeout: Duration,
        routing: WebhookRoutingConfig,
        lookup: &mut F,
    ) -> Result<Self, WebhookError>
    where
        F: FnMut(&str, &'static str) -> Result<Option<String>, WebhookError>,
    {
        if mode == RunMode::DryRun {
            return Ok(Self::new(routing, None, BTreeMap::new()));
        }
        let worktrees = configured_worktrees(&routing);
        let legacy = resolve_default_webhook(&routing, &worktrees, timeout, lookup)?
            .map(WebhookWakeupDispatcher::with_curl)
            .transpose()?;
        let workflow_dir = routing
            .workflow_config_dir
            .as_deref()
            .or(routing.config_dir.as_deref());
        let mut destinations = BTreeMap::new();
        for (name, spec) in &routing.destinations {
            if let Some(config) =
                resolve_named_destination(name, spec, workflow_dir, &worktrees, timeout, lookup)?
            {
                destinations.insert(name.clone(), WebhookWakeupDispatcher::with_curl(config)?);
            }
        }
        Ok(Self::new(routing, legacy, destinations))
    }
}

fn configured_worktrees(routing: &WebhookRoutingConfig) -> Vec<PathBuf> {
    routing
        .contexts
        .values()
        .flat_map(|forges| forges.values())
        .flat_map(|scope| scope.worktrees.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

impl<T: WebhookTransport> WakeupDispatcher for RoutedWebhookDispatcher<T> {
    fn resolve_webhook_target(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        herdr: &HerdrSnapshot,
    ) -> Result<WebhookRouteTarget, RunError> {
        self.routing.resolve_decision_target(decision, state, herdr)
    }

    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.dispatch_with_receipt(batch)
            .map(|(outcome, _)| outcome)
    }

    fn dispatch_with_receipt(
        &self,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        self.dispatch_to_target(&WebhookRouteTarget::Legacy, batch)
    }

    fn dispatch_to_target(
        &self,
        target: &WebhookRouteTarget,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        match target {
            WebhookRouteTarget::Legacy => self
                .legacy
                .as_ref()
                .map_or(Ok((WakeupOutcome::Skipped, None)), |dispatcher| {
                    dispatcher.dispatch_with_receipt(batch)
                }),
            WebhookRouteTarget::Named {
                context,
                destination,
            } => {
                let Some(dispatcher) = self.destinations.get(destination) else {
                    let message = self.routing.destinations.get(destination).map_or_else(
                        || format!("unknown webhook destination `{destination}`"),
                        |spec| missing_destination_hint(destination, context, spec),
                    );
                    return Err(RunError::WakeupDispatch { message });
                };
                dispatcher
                    .dispatch_with_receipt(batch)
                    .map(|(outcome, receipt)| {
                        (
                            outcome,
                            receipt.map(|delivery| delivery.with_route(context, destination)),
                        )
                    })
            }
        }
    }
}
