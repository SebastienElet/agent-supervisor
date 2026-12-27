use agent_supervisor_domain::NonEmptyText;
use serde::{Deserialize, Serialize};

use super::{DecisionRecord, DecisionRecordInput};
use crate::store::{DecisionStatus, DeliveryChannel, StoreError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PersistedWebhookRoute {
    Legacy {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<NonEmptyText>,
    },
    Named {
        context: NonEmptyText,
        destination: NonEmptyText,
    },
}

impl PersistedWebhookRoute {
    #[must_use]
    pub const fn context(&self) -> Option<&NonEmptyText> {
        match self {
            Self::Legacy { context } => context.as_ref(),
            Self::Named { context, .. } => Some(context),
        }
    }
}

impl DecisionRecord {
    /// Records the decision's resolved origin context.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidCombination`] if a different origin context or webhook route
    /// context is already recorded on the decision.
    pub fn set_origin_context(&mut self, context: NonEmptyText) -> Result<(), StoreError> {
        if self
            .origin_context
            .as_ref()
            .is_some_and(|existing| existing != &context)
        {
            return Err(StoreError::InvalidCombination {
                reason: "decision origin_context cannot change to a conflicting context",
            });
        }
        if self
            .webhook_route
            .as_ref()
            .and_then(PersistedWebhookRoute::context)
            .is_some_and(|route_context| route_context != &context)
        {
            return Err(StoreError::InvalidCombination {
                reason: "decision origin_context conflicts with persisted webhook_route context",
            });
        }
        self.origin_context = Some(context);
        Ok(())
    }

    /// Persists the webhook route used for delivery so retries follow the same target.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidCombination`] if the decision uses direct delivery or the
    /// route conflicts with an already-recorded route or origin context.
    pub fn record_webhook_route(&mut self, route: PersistedWebhookRoute) -> Result<(), StoreError> {
        if self.delivery_channel == Some(DeliveryChannel::Direct) {
            return Err(StoreError::InvalidCombination {
                reason: "direct delivery decision cannot carry a webhook_route",
            });
        }
        if let Some(route_context) = route.context()
            && self
                .origin_context
                .as_ref()
                .is_some_and(|existing| existing != route_context)
        {
            return Err(StoreError::InvalidCombination {
                reason: "webhook_route context conflicts with decision origin_context",
            });
        }
        if let Some(existing) = &self.webhook_route
            && existing != &route
        {
            return Err(StoreError::InvalidCombination {
                reason: "decision webhook_route cannot change after delivery attempt",
            });
        }
        if self.origin_context.is_none()
            && let Some(route_context) = route.context()
        {
            self.origin_context = Some(route_context.clone());
        }
        self.webhook_route = Some(route);
        Ok(())
    }

    #[must_use]
    pub const fn origin_context(&self) -> Option<&NonEmptyText> {
        self.origin_context.as_ref()
    }

    #[must_use]
    pub const fn webhook_route(&self) -> Option<&PersistedWebhookRoute> {
        self.webhook_route.as_ref()
    }
}

pub(super) fn validate_delivery_metadata(
    input: &DecisionRecordInput,
    sent: bool,
) -> Result<(), StoreError> {
    if input.direct_submission_unverified {
        if input.delivery_channel != Some(DeliveryChannel::Direct) {
            return Err(StoreError::InvalidCombination {
                reason: "unverified direct submission requires `direct` delivery_channel",
            });
        }
        if input.status != DecisionStatus::Pending {
            return Err(StoreError::InvalidCombination {
                reason: "unverified direct submission is only valid while `pending`",
            });
        }
    }
    if input.delivery_channel == Some(DeliveryChannel::Webhook) && !sent {
        return Err(StoreError::InvalidCombination {
            reason: "webhook delivery_channel requires a `sent` transition",
        });
    }
    if input.delivery_channel == Some(DeliveryChannel::Direct) && input.webhook_route.is_some() {
        return Err(StoreError::InvalidCombination {
            reason: "direct delivery_channel cannot carry a webhook_route",
        });
    }
    if let (Some(origin), Some(route_context)) = (
        input.origin_context.as_ref(),
        input
            .webhook_route
            .as_ref()
            .and_then(PersistedWebhookRoute::context),
    ) && origin != route_context
    {
        return Err(StoreError::InvalidCombination {
            reason: "decision origin_context conflicts with webhook_route context",
        });
    }
    Ok(())
}
