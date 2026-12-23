use std::{collections::BTreeMap, num::NonZeroU32};

use agent_supervisor_domain::{AgentStatus, HerdrId, SessionId, Timestamp};
use agent_supervisor_store::{
    loop_detection::{
        AttemptLoopState, ConfirmedIncidentLink, LoopDetectionConfig, LoopDetectionCounters,
        LoopDetectionReport, LoopDetectionState, LoopWarning, LoopWarningKind,
    },
    session_events::StoredSessionEvent,
};

use super::{
    failures::apply_session_events,
    git::{WorktreeDiffSnapshot, sha256_hex},
    oscillation::apply_worktree_diff,
};

#[derive(Debug, Clone, Default)]
pub struct SubjectSignals {
    pub subject_key: String,
    pub task: Option<String>,
    pub session: Option<SessionId>,
    pub terminal_id: Option<HerdrId>,
    pub workspace_id: Option<HerdrId>,
    pub attempt: Option<NonZeroU32>,
    pub herdr_status: Option<AgentStatus>,
    pub completion_seq: Option<u64>,
    pub pr_head_sha: Option<String>,
    pub passing_ci_keys: Vec<String>,
    pub in_normal_wait: bool,
    pub worktree_diff: Option<WorktreeDiffSnapshot>,
    pub new_events: Vec<StoredSessionEvent>,
    pub confirmed_incident: Option<ConfirmedIncidentLink>,
}

/// Applies one pass of normalized signals to `state` and returns a deterministic report.
///
/// Pure and side-effect free: never mutates incidents, decisions, dispatch, or external systems.
#[must_use]
pub fn apply_pass(
    state: &mut LoopDetectionState,
    signals: &[SubjectSignals],
    config: LoopDetectionConfig,
    now: &Timestamp,
) -> LoopDetectionReport {
    if !config.enabled {
        return LoopDetectionReport::default();
    }

    for subject in signals {
        evaluate_subject(state, subject, config, now);
    }

    state.evict_to(config.max_tracked_attempts);

    let mut active_warnings: Vec<LoopWarning> = state
        .attempts
        .values()
        .flat_map(|attempt| attempt.active_warnings.iter().cloned())
        .collect();
    active_warnings.sort_by(|left, right| {
        (&left.subject_key, left.kind, &left.episode_id).cmp(&(
            &right.subject_key,
            right.kind,
            &right.episode_id,
        ))
    });

    LoopDetectionReport {
        enabled: true,
        tracked_attempts: state.attempts.len(),
        active_warnings,
        counters: state.counters,
    }
}

fn evaluate_subject(
    state: &mut LoopDetectionState,
    subject: &SubjectSignals,
    config: LoopDetectionConfig,
    now: &Timestamp,
) {
    let initial_attempt = subject
        .attempt
        .or_else(|| subject.new_events.first().map(|event| event.attempt))
        .unwrap_or(NonZeroU32::MIN);

    let is_new = !state.attempts.contains_key(&subject.subject_key);
    let counters = &mut state.counters;
    let tracker = state
        .attempts
        .entry(subject.subject_key.clone())
        .or_insert_with(|| new_attempt_state(subject, initial_attempt, now));

    refresh_metadata(tracker, subject, now);

    if let Some(incoming_attempt) = subject.attempt
        && incoming_attempt > tracker.attempt
    {
        reset_for_new_attempt(tracker, incoming_attempt, counters);
    }

    if subject.herdr_status == Some(AgentStatus::Done) {
        if has_open_window(tracker) {
            clear_all_windows(tracker);
            counters.resets_on_progress = counters.resets_on_progress.saturating_add(1);
        }
        sync_incident_links(tracker, subject.confirmed_incident.as_ref());
        return;
    }

    apply_authoritative_progress(tracker, subject, is_new, config, counters);
    if let Some(diff) = &subject.worktree_diff {
        apply_worktree_diff(tracker, diff, subject.in_normal_wait, config, now, counters);
    }
    apply_session_events(tracker, subject, config, now, counters);
    sync_incident_links(tracker, subject.confirmed_incident.as_ref());
}

fn new_attempt_state(
    subject: &SubjectSignals,
    attempt: NonZeroU32,
    now: &Timestamp,
) -> AttemptLoopState {
    AttemptLoopState {
        subject_key: subject.subject_key.clone(),
        task: subject.task.clone(),
        session: subject.session.clone(),
        terminal_id: subject.terminal_id.clone(),
        workspace_id: subject.workspace_id.clone(),
        attempt,
        updated_at: now.clone(),
        last_head_oid: None,
        seen_head_oids: Vec::new(),
        last_completion_seq: subject.completion_seq,
        last_pr_head_sha: subject.pr_head_sha.clone(),
        seen_passing_ci: Vec::new(),
        diff_history: Vec::new(),
        failure_window: Vec::new(),
        failure_counts: BTreeMap::new(),
        active_warnings: Vec::new(),
        episode_seq: 0,
    }
}

fn refresh_metadata(tracker: &mut AttemptLoopState, subject: &SubjectSignals, now: &Timestamp) {
    tracker.updated_at = now.clone();
    if subject.task.is_some() {
        tracker.task.clone_from(&subject.task);
    }
    if subject.session.is_some() {
        tracker.session.clone_from(&subject.session);
    }
    if subject.terminal_id.is_some() {
        tracker.terminal_id.clone_from(&subject.terminal_id);
    }
    if subject.workspace_id.is_some() {
        tracker.workspace_id.clone_from(&subject.workspace_id);
    }
}

fn apply_authoritative_progress(
    tracker: &mut AttemptLoopState,
    subject: &SubjectSignals,
    is_new: bool,
    config: LoopDetectionConfig,
    counters: &mut LoopDetectionCounters,
) {
    let mut progressed = !is_new && subject.completion_seq > tracker.last_completion_seq;
    if subject.completion_seq.is_some() {
        tracker.last_completion_seq = subject.completion_seq;
    }

    if let Some(curr_sha) = &subject.pr_head_sha {
        if let Some(prev_sha) = &tracker.last_pr_head_sha
            && prev_sha != curr_sha
        {
            progressed = true;
        }
        tracker.last_pr_head_sha = Some(curr_sha.clone());
    }

    if is_new {
        for key in &subject.passing_ci_keys {
            push_bounded_unique(
                &mut tracker.seen_passing_ci,
                key.clone(),
                config.max_history_per_attempt,
            );
        }
    } else {
        let mut saw_new_ci_pass = false;
        for key in &subject.passing_ci_keys {
            if !tracker.seen_passing_ci.contains(key) {
                saw_new_ci_pass = true;
                push_bounded_unique(
                    &mut tracker.seen_passing_ci,
                    key.clone(),
                    config.max_history_per_attempt,
                );
            }
        }
        if saw_new_ci_pass {
            progressed = true;
        }
    }

    if let Some(diff) = &subject.worktree_diff {
        match tracker.last_head_oid.as_deref() {
            None => {
                tracker.last_head_oid = Some(diff.head_oid.clone());
                push_bounded_unique(
                    &mut tracker.seen_head_oids,
                    diff.head_oid.clone(),
                    config.max_history_per_attempt,
                );
            }
            Some(prev_head) if prev_head != diff.head_oid => {
                let unseen_head = !tracker.seen_head_oids.contains(&diff.head_oid);
                tracker.last_head_oid = Some(diff.head_oid.clone());
                if unseen_head {
                    push_bounded_unique(
                        &mut tracker.seen_head_oids,
                        diff.head_oid.clone(),
                        config.max_history_per_attempt,
                    );
                    progressed = true;
                }
            }
            Some(_) => {}
        }
    }

    if progressed {
        let had_state = has_open_window(tracker);
        clear_all_windows(tracker);
        if had_state {
            counters.resets_on_progress = counters.resets_on_progress.saturating_add(1);
        }
    }
}

pub(super) fn reset_for_new_attempt(
    tracker: &mut AttemptLoopState,
    new_attempt: NonZeroU32,
    counters: &mut LoopDetectionCounters,
) {
    let had_state = has_open_window(tracker);
    tracker.attempt = new_attempt;
    tracker.seen_head_oids.clear();
    tracker.last_head_oid = None;
    tracker.seen_passing_ci.clear();
    clear_all_windows(tracker);
    if had_state {
        counters.resets_on_new_attempt = counters.resets_on_new_attempt.saturating_add(1);
    }
}

fn clear_all_windows(tracker: &mut AttemptLoopState) {
    tracker.diff_history.clear();
    clear_failure_window(tracker);
    tracker.active_warnings.clear();
}

pub(super) fn clear_failure_window(tracker: &mut AttemptLoopState) {
    tracker.failure_window.clear();
    tracker.failure_counts.clear();
    tracker
        .active_warnings
        .retain(|warning| warning.kind != LoopWarningKind::RepeatedToolFailure);
}

pub(super) fn has_failure_state(tracker: &AttemptLoopState) -> bool {
    !tracker.failure_window.is_empty()
        || !tracker.failure_counts.is_empty()
        || tracker
            .active_warnings
            .iter()
            .any(|warning| warning.kind == LoopWarningKind::RepeatedToolFailure)
}

fn has_open_window(tracker: &AttemptLoopState) -> bool {
    !tracker.diff_history.is_empty()
        || has_failure_state(tracker)
        || !tracker.active_warnings.is_empty()
}

fn sync_incident_links(tracker: &mut AttemptLoopState, confirmed: Option<&ConfirmedIncidentLink>) {
    for warning in &mut tracker.active_warnings {
        warning.confirmed_incident = confirmed.cloned();
    }
}

pub(super) fn push_bounded<T>(items: &mut Vec<T>, item: T, max_len: usize) {
    items.push(item);
    if items.len() > max_len {
        let drop_count = items.len().saturating_sub(max_len);
        items.drain(0..drop_count);
    }
}

fn push_bounded_unique(items: &mut Vec<String>, item: String, max_len: usize) {
    if items.contains(&item) {
        return;
    }
    push_bounded(items, item, max_len);
}

pub(super) fn episode_digest(
    subject_key: &str,
    attempt: NonZeroU32,
    episode_seq: u32,
    kind: LoopWarningKind,
    pattern: &str,
) -> String {
    let payload = format!(
        "loop-episode-v1\0{subject_key}\0{}\0{episode_seq}\0{}\0{pattern}",
        attempt.get(),
        kind.as_str()
    );
    sha256_hex(payload.as_bytes())
}
