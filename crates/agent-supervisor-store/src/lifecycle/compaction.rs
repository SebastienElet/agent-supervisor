use std::collections::BTreeSet;

use agent_supervisor_domain::{
    Timestamp, elapsed_seconds,
    lifecycle::{IntentionState, PullRequestLifecycle},
};

use crate::store::StoreError;

use super::{
    CompactionStats, IntentionOutboxEntry, LifecycleEntry, LifecycleRetentionPolicy, LifecycleState,
};

pub(super) const fn is_protected_entry(entry: &LifecycleEntry) -> bool {
    entry.lifecycle.has_in_flight_intention()
        || entry.lifecycle.consumes_capacity()
        || entry.lifecycle.human_escalation().is_awaiting_human()
}

pub(super) fn is_terminal_entry(entry: &LifecycleEntry) -> bool {
    !is_protected_entry(entry)
        && (entry.lifecycle.is_finished()
            || matches!(
                entry.lifecycle.pull_request(),
                PullRequestLifecycle::MergedInEpoch { .. }
                    | PullRequestLifecycle::ClosedInEpoch { .. }
            )
            || entry
                .retained
                .ticket
                .as_ref()
                .is_some_and(|ticket| !ticket.value.state.is_open_for_work()))
}

pub(super) fn compact_state(
    state: &mut LifecycleState,
    now: &Timestamp,
    policy: &LifecycleRetentionPolicy,
) -> CompactionStats {
    let mut summary = CompactionStats::default();

    let expired_keys: Vec<String> = state
        .items
        .iter()
        .filter(|(_, entry)| {
            is_terminal_entry(entry)
                && elapsed_seconds(&entry.updated_at, now)
                    .is_some_and(|age| age >= policy.terminal_retention_secs)
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in expired_keys {
        if state.items.remove(&key).is_some() {
            summary.items_evicted += 1;
        }
    }

    if state.items.len() > policy.max_items {
        let excess = state.items.len().saturating_sub(policy.max_items);
        let mut candidates: Vec<(bool, Timestamp, String)> = state
            .items
            .iter()
            .filter(|(_, entry)| !is_protected_entry(entry))
            .map(|(key, entry)| {
                (
                    !is_terminal_entry(entry),
                    entry.updated_at.clone(),
                    key.clone(),
                )
            })
            .collect();
        candidates.sort();
        for (_, _, key) in candidates.into_iter().take(excess) {
            if state.items.remove(&key).is_some() {
                summary.items_evicted += 1;
            }
        }
    }

    let before_outbox = state.outbox.len();
    state.outbox.retain(|entry| {
        entry.is_in_flight()
            || elapsed_seconds(&entry.updated_at, now)
                .is_none_or(|age| age < policy.terminal_retention_secs)
    });
    summary.outbox_entries_evicted += before_outbox.saturating_sub(state.outbox.len());

    if state.outbox.len() > policy.max_outbox_entries {
        let excess = state.outbox.len().saturating_sub(policy.max_outbox_entries);
        let mut evictable: Vec<(Timestamp, usize)> = state
            .outbox
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.is_in_flight())
            .map(|(idx, entry)| (entry.updated_at.clone(), idx))
            .collect();
        evictable.sort();
        let drop_indices: BTreeSet<usize> = evictable
            .into_iter()
            .take(excess)
            .map(|(_, idx)| idx)
            .collect();
        let before = state.outbox.len();
        let mut idx = 0;
        state.outbox.retain(|_| {
            let keep = !drop_indices.contains(&idx);
            idx += 1;
            keep
        });
        summary.outbox_entries_evicted += before.saturating_sub(state.outbox.len());
    }

    summary
}

pub(super) fn validate_state(
    state: &LifecycleState,
    state_updated_at: &Timestamp,
) -> Result<(), StoreError> {
    for (key, entry) in &state.items {
        if key != &entry.lifecycle.id().to_string() {
            return Err(StoreError::InvalidCombination {
                reason: "lifecycle map key must match work_item_id",
            });
        }
        if &entry.updated_at > state_updated_at {
            return Err(StoreError::InvalidCombination {
                reason: "lifecycle entry updated_at cannot exceed machine state updated_at",
            });
        }
        validate_retained_timestamps(entry, state_updated_at)?;
        if let Some(entry_token) = entry.lifecycle.last_fencing_token()
            && state
                .last_fencing_token
                .is_none_or(|global| entry_token > global)
        {
            return Err(StoreError::InvalidCombination {
                reason: "lifecycle fencing token exceeds persisted high-water mark",
            });
        }
    }

    let mut seen_keys = BTreeSet::new();
    for outbox_entry in &state.outbox {
        validate_outbox_entry(state, outbox_entry, state_updated_at, &mut seen_keys)?;
    }

    for entry in state.items.values() {
        if let Some(active) = entry.lifecycle.active_intention()
            && let Some(outbox_entry) = state
                .outbox
                .iter()
                .find(|record| record.idempotency_key == *active.idempotency_key())
            && (outbox_entry.work_item_id != *entry.lifecycle.id()
                || outbox_entry.kind != active.kind()
                || outbox_entry.fencing_token != active.fencing_token()
                || outbox_entry.cleared)
        {
            return Err(StoreError::InvalidCombination {
                reason: "active intention does not match its durable outbox record",
            });
        }
    }

    Ok(())
}

fn validate_retained_timestamps(
    entry: &LifecycleEntry,
    state_updated_at: &Timestamp,
) -> Result<(), StoreError> {
    let retained = &entry.retained;
    let exceeds = retained
        .ticket
        .as_ref()
        .is_some_and(|dim| &dim.observed_at > state_updated_at)
        || retained
            .pull_request
            .as_ref()
            .is_some_and(|dim| &dim.observed_at > state_updated_at)
        || retained
            .session
            .as_ref()
            .is_some_and(|dim| &dim.observed_at > state_updated_at)
        || retained
            .checkout
            .as_ref()
            .is_some_and(|dim| &dim.observed_at > state_updated_at);
    if exceeds {
        return Err(StoreError::InvalidCombination {
            reason: "retained observation timestamp cannot exceed machine state updated_at",
        });
    }
    Ok(())
}

fn validate_outbox_entry(
    state: &LifecycleState,
    entry: &IntentionOutboxEntry,
    state_updated_at: &Timestamp,
    seen_keys: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    if !seen_keys.insert(entry.idempotency_key.to_string()) {
        return Err(StoreError::InvalidCombination {
            reason: "duplicate idempotency_key in lifecycle intention outbox",
        });
    }
    if entry.created_at > entry.updated_at || &entry.updated_at > state_updated_at {
        return Err(StoreError::InvalidCombination {
            reason: "invalid timestamps in lifecycle intention outbox",
        });
    }
    if state
        .last_fencing_token
        .is_none_or(|global| entry.fencing_token > global)
    {
        return Err(StoreError::InvalidCombination {
            reason: "outbox fencing token exceeds persisted high-water mark",
        });
    }
    if entry.cleared && matches!(entry.state, IntentionState::Dispatched { .. }) {
        return Err(StoreError::InvalidCombination {
            reason: "dispatched outbox intention cannot be marked cleared without confirmation or probe",
        });
    }
    Ok(())
}
