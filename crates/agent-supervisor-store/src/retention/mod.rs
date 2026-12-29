mod plan;

use std::collections::BTreeSet;

use agent_supervisor_domain::{Timestamp, elapsed_seconds};
use serde::{Deserialize, Serialize};

use crate::{
    cleanup::CleanupRecord, control::work_key, lifecycle::LifecycleRetentionPolicy,
    store::MachineState,
};

const DEFAULT_MAX_DECISION_HISTORY: usize = 512;
const DEFAULT_DECISION_HISTORY_RETENTION_SECS: u64 = 30 * 86_400;
const DEFAULT_MAX_PLAN_ENTRIES: usize = 512;
const DEFAULT_MAX_HANDLED_EVENTS: usize = 2_048;
const DEFAULT_MAX_WAKEUPS: usize = 1_024;
const DEFAULT_WAKEUP_RETENTION_SECS: u64 = 8 * 86_400;
const DEFAULT_MAX_CLEANUPS: usize = 256;
const DEFAULT_MAX_PASS_JOURNAL_ENTRIES: usize = 256;
const DEFAULT_PASS_JOURNAL_RETENTION_SECS: u64 = 14 * 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreRetentionPolicy {
    pub lifecycle: LifecycleRetentionPolicy,
    pub max_decision_history: usize,
    pub decision_history_retention_secs: u64,
    pub max_plan_entries: usize,
    pub max_handled_events: usize,
    pub max_wakeups: usize,
    pub wakeup_retention_secs: u64,
    pub max_cleanups: usize,
    pub max_pass_journal_entries: usize,
    pub pass_journal_retention_secs: u64,
}

impl Default for StoreRetentionPolicy {
    fn default() -> Self {
        Self {
            lifecycle: LifecycleRetentionPolicy::default(),
            max_decision_history: DEFAULT_MAX_DECISION_HISTORY,
            decision_history_retention_secs: DEFAULT_DECISION_HISTORY_RETENTION_SECS,
            max_plan_entries: DEFAULT_MAX_PLAN_ENTRIES,
            max_handled_events: DEFAULT_MAX_HANDLED_EVENTS,
            max_wakeups: DEFAULT_MAX_WAKEUPS,
            wakeup_retention_secs: DEFAULT_WAKEUP_RETENTION_SECS,
            max_cleanups: DEFAULT_MAX_CLEANUPS,
            max_pass_journal_entries: DEFAULT_MAX_PASS_JOURNAL_ENTRIES,
            pass_journal_retention_secs: DEFAULT_PASS_JOURNAL_RETENTION_SECS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreCompactionStats {
    pub lifecycle_items_evicted: usize,
    pub outbox_entries_evicted: usize,
    pub decision_history_evicted: usize,
    pub plan_entries_evicted: usize,
    pub handled_events_evicted: usize,
    pub wakeups_evicted: usize,
    pub cleanups_evicted: usize,
    pub pass_journal_entries_evicted: usize,
}

impl StoreCompactionStats {
    #[must_use]
    pub const fn total_evicted(&self) -> usize {
        self.lifecycle_items_evicted
            .saturating_add(self.outbox_entries_evicted)
            .saturating_add(self.decision_history_evicted)
            .saturating_add(self.plan_entries_evicted)
            .saturating_add(self.handled_events_evicted)
            .saturating_add(self.wakeups_evicted)
            .saturating_add(self.cleanups_evicted)
            .saturating_add(self.pass_journal_entries_evicted)
    }
}

pub(crate) fn compact_machine_state(
    machine: &mut MachineState,
    now: &Timestamp,
    policy: &StoreRetentionPolicy,
) -> StoreCompactionStats {
    let mut summary = StoreCompactionStats::default();

    let lifecycle_summary = machine.lifecycles_mut().compact(now, &policy.lifecycle);
    summary.lifecycle_items_evicted = lifecycle_summary.items_evicted;
    summary.outbox_entries_evicted = lifecycle_summary.outbox_entries_evicted;

    let protected_decisions = collect_protected_decision_ids(machine);
    let protected_work_keys = collect_protected_work_keys(machine);
    let active_event_ids: BTreeSet<agent_supervisor_domain::EventId> = machine
        .decisions()
        .iter()
        .flat_map(|decision| decision.event_ids().iter().cloned())
        .collect();
    let active_decision_ids: BTreeSet<String> = machine
        .decisions()
        .iter()
        .map(|decision| decision.id().to_string())
        .collect();

    summary.decision_history_evicted =
        compact_decision_history(machine.history_mut(), now, policy, &protected_decisions);
    summary.cleanups_evicted = compact_cleanups(machine.cleanups_mut(), now, policy);

    let plan_delta = plan::compact_plan_state(
        machine.planning_mut(),
        now,
        policy,
        &protected_work_keys,
        &active_decision_ids,
        &active_event_ids,
    );
    summary.plan_entries_evicted = plan_delta.plan_entries;
    summary.handled_events_evicted = plan_delta.handled_events;
    summary.wakeups_evicted = plan_delta.wakeups;

    summary
}

fn collect_protected_decision_ids(machine: &MachineState) -> BTreeSet<String> {
    let mut protected = BTreeSet::new();
    for execution in machine.planning().executions.values() {
        protected.insert(execution.decision_id.clone());
    }
    for cleanup in machine.planning().session_cleanups.values() {
        if let Some(retained) = &cleanup.retained {
            protected.insert(retained.decision_id.clone());
        }
    }
    for review in machine.planning().direct_reviews.values() {
        if let Some(continuation) = &review.continuation
            && (!review.verdict_observed || !continuation.consumed)
        {
            protected.insert(continuation.decision_id.to_string());
            protected.insert(continuation.source_decision_id.to_string());
        }
        if let Some(stopped) = &review.stopped
            && machine
                .planning()
                .session_cleanups
                .get(stopped.terminal_id.as_str())
                .is_some_and(|cleanup| !cleanup.closed || cleanup.retained.is_some())
        {
            protected.insert(stopped.decision_id.to_string());
        }
        if let Some(disposition) = &review.disposition
            && machine
                .planning()
                .session_cleanups
                .get(disposition.terminal_id.as_str())
                .is_some_and(|cleanup| !cleanup.closed || cleanup.retained.is_some())
        {
            protected.insert(disposition.decision_id.to_string());
        }
    }
    for validation in machine.planning().post_merge_validations.values() {
        if validation.active
            && let Some(decision_id) = &validation.decision_id
        {
            protected.insert(decision_id.to_string());
        }
    }
    protected
}

fn collect_protected_work_keys(machine: &MachineState) -> BTreeSet<String> {
    let mut protected = BTreeSet::new();
    for key in machine.planning().executions.keys() {
        protected.insert(key.clone());
    }
    for (work, validation) in &machine.planning().post_merge_validations {
        if validation.active {
            protected.insert(work.clone());
        }
    }
    for cleanup in machine.planning().session_cleanups.values() {
        if !cleanup.closed || cleanup.retained.is_some() {
            protected.insert(cleanup.work_id.clone());
        }
    }
    for decision in machine.decisions() {
        for event in decision.event_ids() {
            protected.insert(work_key(event));
        }
    }
    protected
}

fn compact_decision_history(
    history: &mut Vec<crate::store::DecisionRecord>,
    now: &Timestamp,
    policy: &StoreRetentionPolicy,
    protected_ids: &BTreeSet<String>,
) -> usize {
    let before = history.len();
    history.retain(|decision| {
        protected_ids.contains(decision.id().as_str())
            || elapsed_seconds(decision.updated_at(), now)
                .is_none_or(|age| age < policy.decision_history_retention_secs)
    });
    let mut evicted = before.saturating_sub(history.len());

    if history.len() > policy.max_decision_history {
        let excess = history.len().saturating_sub(policy.max_decision_history);
        let mut candidates: Vec<(Timestamp, String, usize)> = history
            .iter()
            .enumerate()
            .filter(|(_, decision)| !protected_ids.contains(decision.id().as_str()))
            .map(|(idx, decision)| {
                (
                    decision.updated_at().clone(),
                    decision.id().to_string(),
                    idx,
                )
            })
            .collect();
        candidates.sort();
        let drop_indices: BTreeSet<usize> = candidates
            .into_iter()
            .take(excess)
            .map(|(_, _, idx)| idx)
            .collect();
        let before_cap = history.len();
        let mut idx = 0usize;
        history.retain(|_| {
            let keep = !drop_indices.contains(&idx);
            idx = idx.saturating_add(1);
            keep
        });
        evicted = evicted.saturating_add(before_cap.saturating_sub(history.len()));
    }
    evicted
}

fn compact_cleanups(
    cleanups: &mut Vec<CleanupRecord>,
    now: &Timestamp,
    policy: &StoreRetentionPolicy,
) -> usize {
    let before = cleanups.len();
    cleanups.retain(|record| {
        if !record.complete {
            return true;
        }
        latest_cleanup_event_at(&record.events).is_none_or(|at| {
            elapsed_seconds(at, now)
                .is_none_or(|age| age < policy.lifecycle.terminal_retention_secs)
        })
    });
    let mut evicted = before.saturating_sub(cleanups.len());

    if cleanups.len() > policy.max_cleanups {
        let excess = cleanups.len().saturating_sub(policy.max_cleanups);
        let mut candidates: Vec<(Option<Timestamp>, String, u64, usize)> = cleanups
            .iter()
            .enumerate()
            .filter(|(_, record)| record.complete)
            .map(|(idx, record)| {
                (
                    latest_cleanup_event_at(&record.events).cloned(),
                    record.repository.to_string(),
                    record.number.get(),
                    idx,
                )
            })
            .collect();
        candidates.sort();
        let drop_indices: BTreeSet<usize> = candidates
            .into_iter()
            .take(excess)
            .map(|(_, _, _, idx)| idx)
            .collect();
        let before_cap = cleanups.len();
        let mut idx = 0usize;
        cleanups.retain(|_| {
            let keep = !drop_indices.contains(&idx);
            idx = idx.saturating_add(1);
            keep
        });
        evicted = evicted.saturating_add(before_cap.saturating_sub(cleanups.len()));
    }
    evicted
}

pub(super) fn latest_cleanup_event_at(
    events: &[crate::cleanup::CleanupEvent],
) -> Option<&Timestamp> {
    events.iter().map(|event| &event.at).max()
}
