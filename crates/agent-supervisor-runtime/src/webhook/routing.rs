use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use agent_supervisor_config::{
    Forge as ConfigForge, SourceContexts, WebhookDestinationConfig, WorkflowConfig,
};
use agent_supervisor_domain::{AdapterResult, EventId, Forge as DomainForge, Tracker};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::store::{DecisionRecord, MachineState, RunMode};
use agent_supervisor_webhook::{
    CurlWebhookTransport, WebhookConfig, WebhookDelivery, WebhookError, WebhookTransport,
    WebhookWakeupDispatcher,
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
    pub destinations: BTreeMap<String, WebhookDestinationConfig>,
    pub context_destinations: BTreeMap<String, String>,
    pub contexts: SourceContexts,
    pub active_context: Option<String>,
}

impl WebhookRoutingConfig {
    #[must_use]
    pub fn from_workflow_config(config: &WorkflowConfig, active_context: Option<String>) -> Self {
        Self {
            destinations: config.webhooks().clone(),
            context_destinations: config.context_webhooks(),
            contexts: config.source_contexts().clone(),
            active_context,
        }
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
        if let Some(context) = &self.active_context {
            return Ok(self.target_for_context(context));
        }

        let mut targets = BTreeSet::new();
        for (forge, repository) in decision_repositories(decision, state, herdr) {
            for (context, forges) in &self.contexts {
                if forges
                    .get(&forge)
                    .is_some_and(|scope| scope.repos.iter().any(|repo| repo == &repository))
                {
                    targets.insert(self.target_for_context(context));
                }
            }
        }

        let mut iter = targets.into_iter();
        match (iter.next(), iter.next()) {
            (None, _) => Ok(WebhookRouteTarget::Legacy),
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

fn decision_repositories(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
) -> BTreeSet<(ConfigForge, String)> {
    let mut repositories = BTreeSet::new();
    for event in decision.event_ids() {
        match event {
            EventId::PullRequestHead { pr, .. }
            | EventId::CiRun { pr, .. }
            | EventId::Review { pr, .. }
            | EventId::Comment { pr, .. }
            | EventId::Task { pr, .. } => {
                if let Some(forge) = to_config_forge(pr.forge()) {
                    repositories.insert((forge, pr.repository().to_string()));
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
                    repositories.insert((ConfigForge::Github, repo));
                }
            }
            EventId::Herdr { terminal_id, .. } => {
                if let Some(repo) = herdr
                    .agents()
                    .iter()
                    .find(|agent| agent.terminal_id() == terminal_id)
                    .and_then(|agent| {
                        agent
                            .issue_key()
                            .and_then(|key| parse_issue_repository(key.as_str()))
                    })
                {
                    repositories.insert((ConfigForge::Github, repo));
                } else if let Some(repo) = state
                    .planning()
                    .executions
                    .iter()
                    .find(|(_, execution)| execution.terminal_id == terminal_id.as_str())
                    .and_then(|(work_id, _)| parse_work_repository(work_id))
                {
                    repositories.insert(repo);
                }
            }
        }
    }
    repositories
}

const fn to_config_forge(forge: DomainForge) -> Option<ConfigForge> {
    match forge {
        DomainForge::Github => Some(ConfigForge::Github),
        DomainForge::Bitbucket => Some(ConfigForge::Bitbucket),
        DomainForge::Gitlab => None,
    }
}

fn parse_issue_repository(key: &str) -> Option<String> {
    let (repo, _) = key.rsplit_once('#')?;
    (!repo.is_empty()).then(|| repo.to_owned())
}

fn parse_work_repository(work_id: &str) -> Option<(ConfigForge, String)> {
    if let Some(rest) = work_id.strip_prefix("pr:") {
        let (forge_raw, rest) = rest.split_once(':')?;
        let (repo, _) = rest.rsplit_once('#')?;
        let forge = match forge_raw {
            "github" => ConfigForge::Github,
            "bitbucket" => ConfigForge::Bitbucket,
            _ => return None,
        };
        return (!repo.is_empty()).then(|| (forge, repo.to_owned()));
    }
    parse_issue_repository(work_id).map(|repo| (ConfigForge::Github, repo))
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
    /// Resolves legacy and per-destination webhook dispatchers from process environment variables.
    ///
    /// In [`RunMode::DryRun`], returns an inert dispatcher without inspecting environment
    /// variables. In [`RunMode::Live`], partial or invalid environment variables fail closed.
    ///
    /// # Errors
    /// Returns [`WebhookError`] on partial or invalid webhook environment configuration.
    pub fn from_env_for_mode(
        mode: RunMode,
        timeout: Duration,
        routing: WebhookRoutingConfig,
    ) -> Result<Self, WebhookError> {
        if mode == RunMode::DryRun {
            return Ok(Self::new(routing, None, BTreeMap::new()));
        }
        let legacy = match WebhookConfig::optional_from_env()? {
            None => None,
            Some(config) => Some(WebhookWakeupDispatcher::with_curl(
                config.with_timeout(timeout)?,
            )?),
        };
        let mut destinations = BTreeMap::new();
        for (name, spec) in &routing.destinations {
            if let Some(config) =
                WebhookConfig::optional_from_env_vars(name, &spec.url_env, &spec.secret_env)?
            {
                destinations.insert(
                    name.clone(),
                    WebhookWakeupDispatcher::with_curl(config.with_timeout(timeout)?)?,
                );
            }
        }
        Ok(Self::new(routing, legacy, destinations))
    }

    /// Resolves legacy and per-destination webhook dispatchers using an explicit environment reader.
    ///
    /// # Errors
    /// Returns [`WebhookError`] on partial or invalid webhook environment configuration.
    pub fn from_env_for_mode_with<F>(
        mode: RunMode,
        timeout: Duration,
        routing: WebhookRoutingConfig,
        mut lookup: F,
    ) -> Result<Self, WebhookError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        if mode == RunMode::DryRun {
            return Ok(Self::new(routing, None, BTreeMap::new()));
        }
        let legacy = match WebhookConfig::optional_from_env_with(&mut lookup)? {
            None => None,
            Some(config) => Some(WebhookWakeupDispatcher::with_curl(
                config.with_timeout(timeout)?,
            )?),
        };
        let mut destinations = BTreeMap::new();
        for (name, spec) in &routing.destinations {
            if let Some(config) = WebhookConfig::optional_from_env_vars_with(
                name,
                &spec.url_env,
                &spec.secret_env,
                &mut lookup,
            )? {
                destinations.insert(
                    name.clone(),
                    WebhookWakeupDispatcher::with_curl(config.with_timeout(timeout)?)?,
                );
            }
        }
        Ok(Self::new(routing, legacy, destinations))
    }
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
                        |spec| {
                            format!(
                                "webhook destination `{destination}` for context `{context}` is not configured (set {} and {})",
                                spec.url_env, spec.secret_env
                            )
                        },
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
