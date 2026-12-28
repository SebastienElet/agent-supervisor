mod compaction;
mod model;

pub use model::{
    CompactionStats, DEFAULT_INTENTION_LEASE_TTL_SECS, DEFAULT_MAX_LIFECYCLE_ITEMS,
    DEFAULT_MAX_OUTBOX_ENTRIES, DEFAULT_OBSERVATION_STALE_BUDGET_SECS,
    DEFAULT_TERMINAL_RETENTION_SECS, IntentionOutboxEntry, IntentionTarget, LifecycleEntry,
    LifecycleRetentionPolicy, LifecycleStoreError, RetainedDimension, RetainedWorkItemObservations,
};

use std::{collections::BTreeMap, time::Duration};

use agent_supervisor_domain::{
    CoordinatorId, NonEmptyText, Timestamp, add_duration,
    lifecycle::{
        ActiveIntention, FencingToken, IdempotencyKey, IntentionKind, IntentionState,
        LifecycleError, OwnershipLease, ProbeOutcome, ProbeResolution, Repository, TicketIdentity,
        WorkItemId, WorkItemLifecycle,
    },
};
use serde::{Deserialize, Serialize};

use crate::store::StoreError;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LifecycleState {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) items: BTreeMap<String, LifecycleEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) outbox: Vec<IntentionOutboxEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) last_fencing_token: Option<FencingToken>,
}

impl LifecycleState {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            items: BTreeMap::new(),
            outbox: Vec::new(),
            last_fencing_token: None,
        }
    }

    pub(crate) const fn from_parts(
        items: BTreeMap<String, LifecycleEntry>,
        outbox: Vec<IntentionOutboxEntry>,
        last_fencing_token: Option<FencingToken>,
    ) -> Self {
        Self {
            items,
            outbox,
            last_fencing_token,
        }
    }

    pub(crate) const fn is_entry_protected(entry: &LifecycleEntry) -> bool {
        compaction::is_protected_entry(entry)
    }

    pub(crate) const fn is_entry_terminal(entry: &LifecycleEntry) -> bool {
        compaction::is_terminal_entry(entry)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.outbox.is_empty() && self.last_fencing_token.is_none()
    }

    #[must_use]
    pub const fn items(&self) -> &BTreeMap<String, LifecycleEntry> {
        &self.items
    }

    #[must_use]
    pub fn outbox(&self) -> &[IntentionOutboxEntry] {
        &self.outbox
    }

    #[must_use]
    pub const fn last_fencing_token(&self) -> Option<FencingToken> {
        self.last_fencing_token
    }

    #[must_use]
    pub fn get(&self, id: &WorkItemId) -> Option<&LifecycleEntry> {
        self.items.get(&id.to_string())
    }

    pub fn get_mut(&mut self, id: &WorkItemId) -> Option<&mut LifecycleEntry> {
        self.items.get_mut(&id.to_string())
    }

    pub fn entry_or_create(&mut self, id: WorkItemId, now: Timestamp) -> &mut LifecycleEntry {
        let key = id.to_string();
        self.items
            .entry(key)
            .or_insert_with(|| LifecycleEntry::new(id, now))
    }

    #[must_use]
    pub fn latest_for_ticket(
        &self,
        repository: &Repository,
        ticket: &TicketIdentity,
    ) -> Option<&LifecycleEntry> {
        self.items
            .values()
            .filter(|entry| {
                entry.lifecycle.id().repository() == repository
                    && entry.lifecycle.id().ticket() == ticket
            })
            .max_by_key(|entry| entry.lifecycle.id().epoch())
    }

    #[must_use]
    pub fn outbox_entry(&self, key: &IdempotencyKey) -> Option<&IntentionOutboxEntry> {
        self.outbox
            .iter()
            .find(|entry| entry.idempotency_key == *key)
    }

    /// Validates persisted lifecycle invariants against the parent machine state timestamp.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidCombination`] if any map key, timestamp, fencing token, or
    /// outbox invariant is violated.
    pub fn validate(&self, state_updated_at: &Timestamp) -> Result<(), StoreError> {
        compaction::validate_state(self, state_updated_at)
    }

    /// Enforces explicit bounded retention on persisted work-item lifecycles and outbox records
    /// without evicting active, in-flight, capacity-holding, or human-escalated entries.
    pub fn compact(
        &mut self,
        now: &Timestamp,
        policy: &LifecycleRetentionPolicy,
    ) -> CompactionStats {
        compaction::compact_state(self, now, policy)
    }

    /// Registers a `Pending` intention with a monotonic fencing token and deterministic
    /// idempotency key, recording it in both the aggregate and the durable outbox.
    ///
    /// # Errors
    /// Returns [`LifecycleStoreError`] if an intention is already active, probing is required,
    /// the fencing token or attempt counter overflows, or the lease window is invalid.
    pub fn register_pending_intention(
        &mut self,
        id: &WorkItemId,
        kind: IntentionKind,
        owner: CoordinatorId,
        target: IntentionTarget,
        now: Timestamp,
        lease_ttl_secs: u64,
    ) -> Result<ActiveIntention, LifecycleStoreError> {
        let next_token = self.next_fencing_token_for(id)?;
        let expires_at = add_duration(&now, Duration::from_secs(lease_ttl_secs.max(1)))?;
        let lease = OwnershipLease::new(owner, next_token, now.clone(), expires_at)?;

        let entry = self.entry_mut_or_err(id)?;
        let attempt = entry.next_attempt;
        let next_attempt = attempt
            .checked_add(1)
            .ok_or_else(|| LifecycleStoreError::AttemptOverflow { id: id.clone() })?;
        let idempotency_key = IdempotencyKey::derive(id, kind, attempt);
        let intention =
            ActiveIntention::new_pending(idempotency_key.clone(), kind, lease, now.clone());

        entry.lifecycle.register_intention(intention.clone())?;
        entry.next_attempt = next_attempt;
        entry.updated_at = now.clone();
        self.last_fencing_token = Some(next_token);
        self.outbox.push(IntentionOutboxEntry {
            work_item_id: id.clone(),
            idempotency_key,
            kind,
            fencing_token: next_token,
            state: IntentionState::Pending {
                created_at: now.clone(),
            },
            target,
            created_at: now.clone(),
            updated_at: now,
            cleared: false,
        });
        Ok(intention)
    }

    /// Transitions the active `Pending` intention to `Dispatched` and updates its outbox record.
    ///
    /// # Errors
    /// Returns [`LifecycleStoreError`] if the work item is absent, the token is stale, or the
    /// transition is invalid.
    pub fn mark_intention_dispatched(
        &mut self,
        id: &WorkItemId,
        token: FencingToken,
        target_update: Option<IntentionTarget>,
        now: Timestamp,
    ) -> Result<(), LifecycleStoreError> {
        self.update_intention(
            id,
            now,
            |lifecycle, at| lifecycle.mark_intention_dispatched(token, at),
            |outbox_entry, (), at| {
                outbox_entry.state = IntentionState::Dispatched { dispatched_at: at };
                if let Some(update) = target_update {
                    outbox_entry.target.merge_from(update);
                }
            },
        )
    }

    /// Marks the active intention as `Uncertain` in both the aggregate and durable outbox.
    ///
    /// # Errors
    /// Returns [`LifecycleStoreError`] if the work item is absent, the token is stale, or the
    /// intention is already confirmed.
    pub fn mark_intention_uncertain(
        &mut self,
        id: &WorkItemId,
        token: FencingToken,
        reason: NonEmptyText,
        now: Timestamp,
    ) -> Result<(), LifecycleStoreError> {
        let outbox_reason = reason.clone();
        self.update_intention(
            id,
            now,
            |lifecycle, at| lifecycle.mark_intention_uncertain(token, at, reason),
            |outbox_entry, (), at| {
                outbox_entry.state = IntentionState::Uncertain {
                    uncertain_since: at,
                    reason: outbox_reason,
                };
            },
        )
    }

    /// Confirms the active `Dispatched` intention and updates its durable outbox record.
    ///
    /// # Errors
    /// Returns [`LifecycleStoreError`] if the work item is absent, the token is stale, or probing
    /// is required before confirmation.
    pub fn confirm_intention(
        &mut self,
        id: &WorkItemId,
        token: FencingToken,
        now: Timestamp,
    ) -> Result<(), LifecycleStoreError> {
        self.update_intention(
            id,
            now,
            |lifecycle, at| lifecycle.confirm_intention(token, at),
            |outbox_entry, (), at| {
                outbox_entry.state = IntentionState::Confirmed { confirmed_at: at };
            },
        )
    }

    /// Clears a `Confirmed` intention from the aggregate after its effects have been absorbed.
    ///
    /// # Errors
    /// Returns [`LifecycleStoreError`] if the work item is absent, the token is stale, or the
    /// intention is not confirmed.
    pub fn clear_confirmed_intention(
        &mut self,
        id: &WorkItemId,
        token: FencingToken,
        now: Timestamp,
    ) -> Result<(), LifecycleStoreError> {
        self.update_intention(
            id,
            now,
            |lifecycle, _| lifecycle.clear_confirmed_intention(token),
            |outbox_entry, (), _| {
                outbox_entry.cleared = true;
            },
        )
    }

    /// Resolves an `Uncertain` intention using an external probe result and synchronizes the
    /// durable outbox record.
    ///
    /// # Errors
    /// Returns [`LifecycleStoreError`] if the work item is absent, the token is stale, or the
    /// intention is not `Uncertain`.
    pub fn resolve_uncertain_intention(
        &mut self,
        id: &WorkItemId,
        token: FencingToken,
        outcome: &ProbeOutcome,
        now: Timestamp,
    ) -> Result<ProbeResolution, LifecycleStoreError> {
        self.update_intention(
            id,
            now,
            |lifecycle, at| lifecycle.resolve_uncertain_intention(token, outcome, at),
            |outbox_entry, resolution, at| match resolution {
                ProbeResolution::Confirmed => {
                    outbox_entry.state = IntentionState::Confirmed { confirmed_at: at };
                }
                ProbeResolution::ClearedForReemission => {
                    outbox_entry.cleared = true;
                }
                ProbeResolution::RemainsUncertain => {}
            },
        )
    }

    fn entry_mut_or_err(
        &mut self,
        id: &WorkItemId,
    ) -> Result<&mut LifecycleEntry, LifecycleStoreError> {
        self.items
            .get_mut(&id.to_string())
            .ok_or_else(|| LifecycleStoreError::NotFound { id: id.clone() })
    }

    fn update_intention<T>(
        &mut self,
        id: &WorkItemId,
        now: Timestamp,
        transition: impl FnOnce(&mut WorkItemLifecycle, Timestamp) -> Result<T, LifecycleError>,
        sync_outbox: impl FnOnce(&mut IntentionOutboxEntry, &T, Timestamp),
    ) -> Result<T, LifecycleStoreError> {
        let entry = self.entry_mut_or_err(id)?;
        let idempotency_key = entry
            .lifecycle
            .active_intention()
            .map(|intention| intention.idempotency_key().clone());
        let output = transition(&mut entry.lifecycle, now.clone())?;
        entry.updated_at = now.clone();
        if let Some(idempotency_key) = idempotency_key
            && let Some(outbox_entry) = self
                .outbox
                .iter_mut()
                .find(|record| record.idempotency_key == idempotency_key)
        {
            sync_outbox(outbox_entry, &output, now.clone());
            outbox_entry.updated_at = now;
        }
        Ok(output)
    }

    /// Opens the next work-item epoch for a reopened ticket while preserving fencing monotonicity.
    ///
    /// # Errors
    /// Returns [`LifecycleStoreError`] if the work item is absent, has an in-flight intention, or
    /// the epoch counter overflows.
    pub fn reopen_next_epoch(
        &mut self,
        id: &WorkItemId,
        now: Timestamp,
    ) -> Result<WorkItemId, LifecycleStoreError> {
        let key = id.to_string();
        let current = self
            .items
            .get(&key)
            .ok_or_else(|| LifecycleStoreError::NotFound { id: id.clone() })?;
        let next_lifecycle = current.lifecycle.reopen_next_epoch()?;
        let next_id = next_lifecycle.id().clone();
        let next_key = next_id.to_string();
        self.items.insert(
            next_key,
            LifecycleEntry {
                lifecycle: next_lifecycle,
                updated_at: now,
                next_attempt: std::num::NonZeroU64::MIN,
                retained: RetainedWorkItemObservations::default(),
            },
        );
        Ok(next_id)
    }

    fn next_fencing_token_for(&self, id: &WorkItemId) -> Result<FencingToken, LifecycleStoreError> {
        let item_last = self
            .items
            .get(&id.to_string())
            .and_then(|entry| entry.lifecycle.last_fencing_token());
        let high_water = match (self.last_fencing_token, item_last) {
            (Some(global), Some(local)) => Some(global.max(local)),
            (Some(token), None) | (None, Some(token)) => Some(token),
            (None, None) => None,
        };
        match high_water {
            Some(token) => Ok(token.next()?),
            None => Ok(FencingToken::INITIAL),
        }
    }
}
