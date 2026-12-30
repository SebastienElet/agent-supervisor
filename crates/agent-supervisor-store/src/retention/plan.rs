use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{EventId, Timestamp, elapsed_seconds};

use crate::{
    cleanup::SessionCleanup,
    planning::{DirectReview, PlanState},
};

use super::{StoreRetentionPolicy, latest_cleanup_event_at};

const LINEAR_RESERVATION_WINDOW_SECS: u64 = 300;

pub(super) struct PlanCompactionDelta {
    pub plan_entries: usize,
    pub handled_events: usize,
    pub wakeups: usize,
}

pub(super) fn compact_plan_state(
    planning: &mut PlanState,
    now: &Timestamp,
    policy: &StoreRetentionPolicy,
    protected_work_keys: &BTreeSet<String>,
    active_decision_ids: &BTreeSet<String>,
    active_event_ids: &BTreeSet<EventId>,
) -> PlanCompactionDelta {
    let mut plan_evicted = 0usize;
    let execution_keys: BTreeSet<String> = planning.executions.keys().cloned().collect();

    plan_evicted = plan_evicted.saturating_add(cap_btree_map_lex(
        &mut planning.reviews,
        policy.max_plan_entries,
        protected_work_keys,
    ));
    plan_evicted = plan_evicted.saturating_add(compact_direct_reviews(
        &mut planning.direct_reviews,
        &planning.session_cleanups,
        policy.max_plan_entries,
        active_event_ids,
    ));
    plan_evicted = plan_evicted.saturating_add(compact_post_merge_validations(
        &mut planning.post_merge_validations,
        policy.max_plan_entries,
        protected_work_keys,
    ));
    plan_evicted = plan_evicted.saturating_add(compact_session_cleanups(
        &mut planning.session_cleanups,
        now,
        policy,
    ));
    let active_terminals: BTreeSet<String> = planning
        .executions
        .values()
        .map(|execution| execution.terminal_id.clone())
        .chain(planning.session_cleanups.keys().cloned())
        .collect();
    plan_evicted = plan_evicted.saturating_add(cap_btree_map_lex(
        &mut planning.claude_sessions,
        policy.max_plan_entries,
        &active_terminals,
    ));
    plan_evicted = plan_evicted.saturating_add(cap_btree_set_lex(
        &mut planning.profiled_work,
        policy.max_plan_entries,
        &execution_keys,
    ));
    plan_evicted = plan_evicted.saturating_add(cap_btree_map_lex(
        &mut planning.ci_attempts,
        policy.max_plan_entries,
        protected_work_keys,
    ));
    plan_evicted = plan_evicted.saturating_add(cap_btree_set_lex(
        &mut planning.ci_failures,
        policy.max_plan_entries,
        protected_work_keys,
    ));
    plan_evicted = plan_evicted.saturating_add(cap_btree_map_lex(
        &mut planning.ci_log_diagnostics,
        policy.max_plan_entries,
        protected_work_keys,
    ));
    plan_evicted = plan_evicted.saturating_add(cap_btree_map_lex(
        &mut planning.step_visits,
        policy.max_plan_entries,
        protected_work_keys,
    ));
    plan_evicted = plan_evicted.saturating_add(cap_btree_map_lex(
        &mut planning.step_results,
        policy.max_plan_entries,
        protected_work_keys,
    ));
    plan_evicted = plan_evicted.saturating_add(compact_timestamp_map(
        &mut planning.cooldowns,
        now,
        policy.max_plan_entries,
    ));
    plan_evicted = plan_evicted.saturating_add(compact_timestamp_map(
        &mut planning.retry_after,
        now,
        policy.max_plan_entries,
    ));

    let before_linear = planning.linear_status_reservations.len();
    planning.linear_status_reservations.retain(|at| {
        elapsed_seconds(at, now).is_none_or(|age| age < LINEAR_RESERVATION_WINDOW_SECS)
    });
    plan_evicted = plan_evicted
        .saturating_add(before_linear.saturating_sub(planning.linear_status_reservations.len()));

    let mut protected_handled = active_decision_ids.clone();
    protected_handled.extend(protected_work_keys.iter().cloned());
    let handled_events_evicted = cap_btree_set_lex(
        &mut planning.handled_events,
        policy.max_handled_events,
        &protected_handled,
    );
    let wakeups_evicted = compact_wakeups(&mut planning.wakeups, now, policy);

    PlanCompactionDelta {
        plan_entries: plan_evicted,
        handled_events: handled_events_evicted,
        wakeups: wakeups_evicted,
    }
}

fn compact_direct_reviews(
    direct_reviews: &mut BTreeMap<EventId, DirectReview>,
    session_cleanups: &BTreeMap<String, SessionCleanup>,
    max_entries: usize,
    active_event_ids: &BTreeSet<EventId>,
) -> usize {
    if direct_reviews.len() <= max_entries {
        return 0;
    }
    let excess = direct_reviews.len().saturating_sub(max_entries);
    let active_prs: BTreeSet<_> = active_event_ids
        .iter()
        .filter_map(EventId::pull_request)
        .collect();
    let evictable: Vec<_> = direct_reviews
        .iter()
        .filter(|(key, review)| {
            let open_stop_cleanup = review.stopped.as_ref().is_some_and(|stopped| {
                session_cleanups
                    .get(stopped.terminal_id.as_str())
                    .is_some_and(|cleanup| !cleanup.closed || cleanup.retained.is_some())
            });
            let open_disposition_cleanup = review.disposition.as_ref().is_some_and(|disposition| {
                session_cleanups
                    .get(disposition.terminal_id.as_str())
                    .is_some_and(|cleanup| !cleanup.closed || cleanup.retained.is_some())
            });
            let open_work_cleanup = key.pull_request().is_some_and(|pr| {
                let work_id = format!("pr:{pr}");
                session_cleanups.values().any(|cleanup| {
                    cleanup.work_id == work_id && (!cleanup.closed || cleanup.retained.is_some())
                })
            });
            let active_same_pr = key
                .pull_request()
                .is_some_and(|pr| active_prs.contains(&pr));
            (review.verdict_observed || review.stopped.is_some() || review.disposition.is_some())
                && !open_stop_cleanup
                && !open_disposition_cleanup
                && !open_work_cleanup
                && !active_event_ids.contains(*key)
                && !active_same_pr
                && review
                    .continuation
                    .as_ref()
                    .is_none_or(|continuation| continuation.consumed)
        })
        .map(|(key, _)| key.clone())
        .take(excess)
        .collect();
    let mut evicted = 0usize;
    for key in evictable {
        if direct_reviews.remove(&key).is_some() {
            evicted = evicted.saturating_add(1);
        }
    }
    evicted
}

fn compact_post_merge_validations(
    validations: &mut BTreeMap<String, crate::planning::PostMergeValidation>,
    max_entries: usize,
    protected_work_keys: &BTreeSet<String>,
) -> usize {
    if validations.len() <= max_entries {
        return 0;
    }
    let excess = validations.len().saturating_sub(max_entries);
    let evictable: Vec<String> = validations
        .iter()
        .filter(|(work, validation)| !validation.active && !protected_work_keys.contains(*work))
        .map(|(work, _)| work.clone())
        .take(excess)
        .collect();
    let mut evicted = 0usize;
    for work in evictable {
        if validations.remove(&work).is_some() {
            evicted = evicted.saturating_add(1);
        }
    }
    evicted
}

fn compact_session_cleanups(
    cleanups: &mut BTreeMap<String, SessionCleanup>,
    now: &Timestamp,
    policy: &StoreRetentionPolicy,
) -> usize {
    let mut evicted = 0usize;
    let expired: Vec<String> = cleanups
        .iter()
        .filter(|(_, record)| {
            record.closed
                && record.retained.is_none()
                && latest_cleanup_event_at(&record.events).is_some_and(|at| {
                    elapsed_seconds(at, now)
                        .is_some_and(|age| age >= policy.lifecycle.terminal_retention_secs)
                })
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in expired {
        if cleanups.remove(&key).is_some() {
            evicted = evicted.saturating_add(1);
        }
    }

    if cleanups.len() > policy.max_plan_entries {
        let excess = cleanups.len().saturating_sub(policy.max_plan_entries);
        let mut candidates: Vec<(Option<Timestamp>, String)> = cleanups
            .iter()
            .filter(|(_, record)| record.closed && record.retained.is_none())
            .map(|(key, record)| {
                (
                    latest_cleanup_event_at(&record.events).cloned(),
                    key.clone(),
                )
            })
            .collect();
        candidates.sort();
        for (_, key) in candidates.into_iter().take(excess) {
            if cleanups.remove(&key).is_some() {
                evicted = evicted.saturating_add(1);
            }
        }
    }
    evicted
}

fn compact_timestamp_map(
    map: &mut BTreeMap<String, Timestamp>,
    now: &Timestamp,
    max_entries: usize,
) -> usize {
    let before = map.len();
    map.retain(|_, until| &*until >= now);
    let mut evicted = before.saturating_sub(map.len());
    if map.len() > max_entries {
        let excess = map.len().saturating_sub(max_entries);
        let mut candidates: Vec<(Timestamp, String)> = map
            .iter()
            .map(|(key, ts)| (ts.clone(), key.clone()))
            .collect();
        candidates.sort();
        for (_, key) in candidates.into_iter().take(excess) {
            if map.remove(&key).is_some() {
                evicted = evicted.saturating_add(1);
            }
        }
    }
    evicted
}

fn compact_wakeups(
    wakeups: &mut Vec<Timestamp>,
    now: &Timestamp,
    policy: &StoreRetentionPolicy,
) -> usize {
    let before = wakeups.len();
    wakeups
        .retain(|at| elapsed_seconds(at, now).is_none_or(|age| age < policy.wakeup_retention_secs));
    let mut evicted = before.saturating_sub(wakeups.len());
    if wakeups.len() > policy.max_wakeups {
        let excess = wakeups.len().saturating_sub(policy.max_wakeups);
        let mut indexed: Vec<(Timestamp, usize)> = wakeups
            .iter()
            .enumerate()
            .map(|(idx, at)| (at.clone(), idx))
            .collect();
        indexed.sort();
        let drop_indices: BTreeSet<usize> = indexed
            .into_iter()
            .take(excess)
            .map(|(_, idx)| idx)
            .collect();
        let before_cap = wakeups.len();
        let mut idx = 0usize;
        wakeups.retain(|_| {
            let keep = !drop_indices.contains(&idx);
            idx = idx.saturating_add(1);
            keep
        });
        evicted = evicted.saturating_add(before_cap.saturating_sub(wakeups.len()));
    }
    evicted
}

fn cap_btree_map_lex<V>(
    map: &mut BTreeMap<String, V>,
    max_entries: usize,
    protected: &BTreeSet<String>,
) -> usize {
    if map.len() <= max_entries {
        return 0;
    }
    let excess = map.len().saturating_sub(max_entries);
    let to_drop: Vec<String> = map
        .keys()
        .filter(|key| !protected.contains(*key))
        .take(excess)
        .cloned()
        .collect();
    let mut evicted = 0usize;
    for key in to_drop {
        if map.remove(&key).is_some() {
            evicted = evicted.saturating_add(1);
        }
    }
    evicted
}

fn cap_btree_set_lex(
    set: &mut BTreeSet<String>,
    max_entries: usize,
    protected: &BTreeSet<String>,
) -> usize {
    if set.len() <= max_entries {
        return 0;
    }
    let excess = set.len().saturating_sub(max_entries);
    let to_drop: Vec<String> = set
        .iter()
        .filter(|key| !protected.contains(*key))
        .take(excess)
        .cloned()
        .collect();
    let mut evicted = 0usize;
    for key in to_drop {
        if set.remove(&key) {
            evicted = evicted.saturating_add(1);
        }
    }
    evicted
}
