mod dispatcher;
mod lookup;
mod worktrees;

pub use dispatcher::RoutedWebhookDispatcher;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use agent_supervisor_config::{
    SourceContexts, WebhookDestinationConfig, WorkflowConfig, WorkflowForge,
};
use agent_supervisor_domain::{EventId, RepositoryId};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::store::{DecisionRecord, MachineState, PersistedWebhookRoute};

use self::lookup::{
    ContextLookup, RepoLookup, collect_decision_contexts, match_repository_contexts,
};
use crate::run::RunError;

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
    pub context_worktrees: BTreeMap<String, Vec<PathBuf>>,
    pub linear_targets: BTreeMap<String, Vec<RepositoryId>>,
    pub linear_team_targets: BTreeMap<String, RepositoryId>,
}

impl WebhookRoutingConfig {
    #[must_use]
    pub fn from_workflow_config(config: &WorkflowConfig, active_context: Option<String>) -> Self {
        let doc = config.document();
        let mut context_worktrees = BTreeMap::new();
        for (context_name, definition) in &doc.contexts {
            let mut paths = BTreeSet::new();
            for worktree in &definition.worktrees {
                paths.insert(worktree.clone());
            }
            for repo in definition.repositories.values() {
                if let Some(checkout) = &repo.checkout {
                    paths.insert(checkout.clone());
                }
            }
            context_worktrees.insert(context_name.clone(), paths.into_iter().collect());
        }
        let linear_targets = doc
            .linear
            .as_ref()
            .map(|linear| linear.targets.clone())
            .unwrap_or_default();
        let linear_team_targets = doc
            .linear
            .as_ref()
            .filter(|linear| linear.discover)
            .map(|linear| linear.team_targets.clone())
            .unwrap_or_default();
        Self {
            default_webhook: None,
            config_dir: None,
            workflow_config_dir: None,
            destinations: config.webhooks().clone(),
            context_destinations: config.context_webhooks(),
            contexts: config.source_contexts().clone(),
            active_context,
            context_worktrees,
            linear_targets,
            linear_team_targets,
        }
    }

    #[must_use]
    pub fn with_workflow_config_dir(mut self, dir: PathBuf) -> Self {
        self.workflow_config_dir = Some(dir);
        self
    }

    #[must_use]
    pub fn is_declared_context(&self, context: &str) -> bool {
        self.contexts.contains_key(context)
            || self.context_destinations.contains_key(context)
            || self.context_worktrees.contains_key(context)
    }

    /// Resolves a single unambiguous declared context for `decision` from live and persisted
    /// state, returning `None` when the origin is absent, unknown, or ambiguous.
    #[must_use]
    pub fn resolve_unique_context(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        herdr: &HerdrSnapshot,
        worktrees: &[ActiveWorktree],
    ) -> Option<String> {
        let lookup = collect_decision_contexts(self, decision, state, herdr, worktrees);
        if !lookup.unknown_contexts.is_empty() || !lookup.unmatched_repositories.is_empty() {
            return None;
        }
        let mut iter = lookup.contexts.into_iter();
        match (iter.next(), iter.next()) {
            (Some(only), None) => Some(only),
            (None, _) | (Some(_), Some(_)) => None,
        }
    }

    /// Resolves the webhook destination for a decision using persisted routes and the declared
    /// context catalog.
    ///
    /// Returns [`WebhookRouteTarget::Legacy`] when no per-context destination is configured (unless
    /// the decision already carries a persisted named route) or when the decision's proven context
    /// has no bound named destination. Fails closed when per-context destinations are configured
    /// and the decision's origin cannot be reliably established or matches conflicting
    /// destinations.
    ///
    /// # Errors
    /// Returns [`RunError::WebhookOriginUnresolved`] if per-context routing is active and the
    /// decision's origin cannot be reliably established, or [`RunError::WakeupDispatch`] if the
    /// decision matches conflicting destinations.
    pub fn resolve_decision_target(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        herdr: &HerdrSnapshot,
    ) -> Result<WebhookRouteTarget, RunError> {
        if let Some(PersistedWebhookRoute::Named {
            context,
            destination,
        }) = decision.webhook_route()
        {
            return Ok(WebhookRouteTarget::Named {
                context: context.as_str().to_owned(),
                destination: destination.as_str().to_owned(),
            });
        }

        if self.context_destinations.is_empty() {
            return Ok(WebhookRouteTarget::Legacy);
        }

        if let Some(PersistedWebhookRoute::Legacy { context }) = decision.webhook_route() {
            return self.resolve_persisted_legacy_route(decision, context.as_ref(), state, herdr);
        }

        self.resolve_from_evidence(decision, state, herdr)
    }

    fn resolve_persisted_legacy_route(
        &self,
        decision: &DecisionRecord,
        persisted_context: Option<&agent_supervisor_domain::NonEmptyText>,
        state: &MachineState,
        herdr: &HerdrSnapshot,
    ) -> Result<WebhookRouteTarget, RunError> {
        if let Some(ctx) = persisted_context {
            if self.is_declared_context(ctx.as_str())
                && !self.context_destinations.contains_key(ctx.as_str())
            {
                return Ok(WebhookRouteTarget::Legacy);
            }
            return Err(RunError::WebhookOriginUnresolved {
                decision_id: decision.id().clone(),
                message: format!(
                    "persisted default webhook route for context `{ctx}` conflicts with current per-context webhook routing"
                ),
            });
        }
        match self.resolve_from_evidence(decision, state, herdr)? {
            WebhookRouteTarget::Legacy => Ok(WebhookRouteTarget::Legacy),
            WebhookRouteTarget::Named {
                context,
                destination,
            } => Err(RunError::WebhookOriginUnresolved {
                decision_id: decision.id().clone(),
                message: format!(
                    "decision {} was previously sent via default webhook but context `{context}` now routes to `{destination}`",
                    decision.id()
                ),
            }),
        }
    }

    fn resolve_from_evidence(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        herdr: &HerdrSnapshot,
    ) -> Result<WebhookRouteTarget, RunError> {
        let lookup = collect_decision_contexts(self, decision, state, herdr, &[]);
        if !lookup.unknown_contexts.is_empty() {
            let unknown = lookup
                .unknown_contexts
                .into_iter()
                .collect::<Vec<_>>()
                .join(", ");
            return Err(RunError::WebhookOriginUnresolved {
                decision_id: decision.id().clone(),
                message: format!(
                    "decision {} references undeclared webhook context(s): {unknown}",
                    decision.id()
                ),
            });
        }
        if !lookup.unmatched_repositories.is_empty() {
            let unmatched = lookup
                .unmatched_repositories
                .into_iter()
                .collect::<Vec<_>>()
                .join(", ");
            return Err(RunError::WebhookOriginUnresolved {
                decision_id: decision.id().clone(),
                message: format!(
                    "decision {} references repository outside declared webhook contexts: {unmatched}",
                    decision.id()
                ),
            });
        }

        let mut targets = BTreeSet::new();
        for context in &lookup.contexts {
            targets.insert(self.target_for_context(context));
        }

        let mut iter = targets.into_iter();
        match (iter.next(), iter.next()) {
            (None, _) => Err(RunError::WebhookOriginUnresolved {
                decision_id: decision.id().clone(),
                message: format!(
                    "cannot reliably establish origin context for decision {} while per-context webhook destinations are configured",
                    decision.id()
                ),
            }),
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

    fn verify_batch_target(
        &self,
        target: &WebhookRouteTarget,
        decisions: &[DecisionRecord],
    ) -> Result<(), RunError> {
        for decision in decisions {
            if self.verify_persisted_route_for_target(decision, target)? {
                continue;
            }
            if self.context_destinations.is_empty() {
                continue;
            }
            self.verify_decision_context_for_target(decision, target)?;
        }
        Ok(())
    }

    fn verify_persisted_route_for_target(
        &self,
        decision: &DecisionRecord,
        target: &WebhookRouteTarget,
    ) -> Result<bool, RunError> {
        let Some(route) = decision.webhook_route() else {
            return Ok(false);
        };
        match route {
            PersistedWebhookRoute::Named {
                context,
                destination,
            } => {
                let expected = WebhookRouteTarget::Named {
                    context: context.as_str().to_owned(),
                    destination: destination.as_str().to_owned(),
                };
                if target != &expected {
                    return Err(RunError::WakeupDispatch {
                        message: format!(
                            "decision {} is pinned to {} and cannot be dispatched to {}",
                            decision.id(),
                            describe_target(&expected),
                            describe_target(target)
                        ),
                    });
                }
                Ok(true)
            }
            PersistedWebhookRoute::Legacy { context } => {
                if *target != WebhookRouteTarget::Legacy {
                    return Err(RunError::WakeupDispatch {
                        message: format!(
                            "decision {} is pinned to default webhook and cannot be dispatched to {}",
                            decision.id(),
                            describe_target(target)
                        ),
                    });
                }
                if !self.context_destinations.is_empty()
                    && let Some(ctx) = context
                    && (!self.is_declared_context(ctx.as_str())
                        || self.context_destinations.contains_key(ctx.as_str()))
                {
                    return Err(RunError::WakeupDispatch {
                        message: format!(
                            "decision {} default webhook route for context `{ctx}` conflicts with per-context routing",
                            decision.id()
                        ),
                    });
                }
                Ok(false)
            }
        }
    }

    fn verify_decision_context_for_target(
        &self,
        decision: &DecisionRecord,
        target: &WebhookRouteTarget,
    ) -> Result<(), RunError> {
        let mut verified = if let Some(origin) = decision.origin_context() {
            if !self.is_declared_context(origin.as_str()) {
                return Err(RunError::WakeupDispatch {
                    message: format!(
                        "decision {} references undeclared context `{origin}`",
                        decision.id()
                    ),
                });
            }
            let expected = self.target_for_context(origin.as_str());
            if target != &expected {
                return Err(RunError::WakeupDispatch {
                    message: format!(
                        "decision {} belongs to {} and cannot be dispatched to {}",
                        decision.id(),
                        describe_target(&expected),
                        describe_target(target)
                    ),
                });
            }
            true
        } else {
            false
        };

        let mut lookup = ContextLookup::default();
        for event in decision.event_ids() {
            match event {
                EventId::PullRequestHead { pr, .. }
                | EventId::CiRun { pr, .. }
                | EventId::Review { pr, .. }
                | EventId::Comment { pr, .. }
                | EventId::Task { pr, .. } => {
                    if let Ok(forge) = WorkflowForge::try_from(pr.forge()) {
                        match_repository_contexts(
                            self,
                            &RepoLookup::Forge(forge, pr.repository().to_string()),
                            &mut lookup,
                        );
                    }
                }
                EventId::Ticket { .. } | EventId::TicketComment { .. } | EventId::Herdr { .. } => {}
            }
        }
        if !lookup.unmatched_repositories.is_empty() {
            return Err(RunError::WakeupDispatch {
                message: format!(
                    "decision {} references repository outside declared webhook contexts",
                    decision.id()
                ),
            });
        }
        for context in lookup.contexts {
            let expected = self.target_for_context(&context);
            if target != &expected {
                return Err(RunError::WakeupDispatch {
                    message: format!(
                        "batch target mismatch for decision {}: belongs to {}, cannot send to {}",
                        decision.id(),
                        describe_target(&expected),
                        describe_target(target)
                    ),
                });
            }
            verified = true;
        }
        if !verified {
            return Err(RunError::WakeupDispatch {
                message: format!(
                    "decision {} lacks verified context for {}",
                    decision.id(),
                    describe_target(target)
                ),
            });
        }
        Ok(())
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
