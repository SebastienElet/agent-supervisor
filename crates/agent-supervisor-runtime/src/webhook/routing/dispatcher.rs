use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::store::{DecisionRecord, MachineState, PersistedWebhookRoute, RunMode};
use agent_supervisor_webhook::{
    CurlWebhookTransport, WebhookDelivery, WebhookError, WebhookTransport, WebhookWakeupDispatcher,
    read_env_utf8,
};

use super::{WebhookRouteTarget, WebhookRoutingConfig};
use crate::{
    run::{RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome},
    webhook::resolve::{
        missing_destination_hint, resolve_default_webhook, resolve_named_destination,
    },
};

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
        .chain(routing.context_worktrees.values().flatten().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

impl<T: WebhookTransport> RoutedWebhookDispatcher<T> {
    fn dispatch_supervisor_alert(
        &self,
        send: impl FnOnce(&WebhookWakeupDispatcher<T>) -> Result<WebhookDelivery, RunError>,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        let named = self.routing.active_context.as_ref().and_then(|context| {
            self.routing
                .context_destinations
                .get(context)
                .map(|name| (context.as_str(), name.as_str()))
        });
        let Some(dispatcher) = named.map_or(self.legacy.as_ref(), |(_, name)| {
            self.destinations.get(name)
        }) else {
            return Ok(None);
        };
        let receipt = send(dispatcher)?;
        Ok(Some(match named {
            Some((context, name)) => receipt.with_route(context, name),
            None => receipt,
        }))
    }
}

impl<T: WebhookTransport> WakeupDispatcher for RoutedWebhookDispatcher<T> {
    fn accepts_planned_dispatch(&self) -> bool {
        false
    }

    fn dispatch_supervisor_failure(
        &self,
        now: &agent_supervisor_domain::Timestamp,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        self.dispatch_supervisor_alert(|dispatcher| {
            super::super::send_supervisor_failure(dispatcher, now)
        })
    }

    fn dispatch_self_update_failure(
        &self,
        now: &agent_supervisor_domain::Timestamp,
        report: &crate::self_update::SelfUpdateReport,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        self.dispatch_supervisor_alert(|dispatcher| {
            super::super::send_self_update_failure(dispatcher, now, report)
        })
    }

    fn webhook_routing(&self) -> Option<&WebhookRoutingConfig> {
        Some(&self.routing)
    }

    fn resolve_webhook_target(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        herdr: &HerdrSnapshot,
    ) -> Result<WebhookRouteTarget, RunError> {
        self.routing.resolve_decision_target(decision, state, herdr)
    }

    fn dispatch_with_receipt(
        &self,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        if !self.routing.context_destinations.is_empty() {
            return Err(RunError::WakeupDispatch {
                message: "unrouted webhook dispatch is forbidden when per-context webhook destinations are configured; use dispatch_to_target".to_owned(),
            });
        }
        if let Some(decision) = batch.decisions.iter().find(|decision| {
            matches!(
                decision.webhook_route(),
                Some(PersistedWebhookRoute::Named { .. })
            )
        }) {
            return Err(RunError::WakeupDispatch {
                message: format!(
                    "decision {} is pinned to a named webhook destination and cannot use unrouted dispatch",
                    decision.id()
                ),
            });
        }
        self.dispatch_to_target(&WebhookRouteTarget::Legacy, batch)
    }

    fn dispatch_to_target(
        &self,
        target: &WebhookRouteTarget,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        self.routing.verify_batch_target(target, &batch.decisions)?;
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
