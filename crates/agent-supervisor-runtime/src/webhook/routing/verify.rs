use agent_supervisor_config::WorkflowForge;
use agent_supervisor_store::store::{DecisionRecord, PersistedWebhookRoute};

use super::{
    WebhookRouteTarget, WebhookRoutingConfig, describe_target,
    lookup::{ContextLookup, RepoLookup, match_repository_contexts},
};
use crate::run::RunError;

impl WebhookRoutingConfig {
    pub(super) fn verify_batch_target(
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
            if let Some(pr) = event.pull_request()
                && let Ok(forge) = WorkflowForge::try_from(pr.forge())
            {
                match_repository_contexts(
                    self,
                    &RepoLookup::Forge(forge, pr.repository().to_string()),
                    &mut lookup,
                );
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
