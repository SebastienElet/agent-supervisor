use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::loop_detection::{
    AttemptLoopState, DiffFingerprintSample, LoopDetectionConfig, LoopDetectionCounters,
    LoopWarning, LoopWarningKind,
};

use super::{
    evaluate::{clear_failure_window, episode_digest, has_failure_state, push_bounded},
    git::WorktreeDiffSnapshot,
};

const MAX_RECENT_FINGERPRINTS: usize = 8;

pub(super) fn apply_worktree_diff(
    tracker: &mut AttemptLoopState,
    diff: &WorktreeDiffSnapshot,
    in_normal_wait: bool,
    config: LoopDetectionConfig,
    now: &Timestamp,
    counters: &mut LoopDetectionCounters,
) {
    if tracker.diff_history.is_empty() {
        tracker.diff_history.push(DiffFingerprintSample {
            fingerprint: diff.diff_fingerprint.clone(),
            first_seen: now.clone(),
            last_seen: now.clone(),
        });
        return;
    }

    if let Some(last) = tracker.diff_history.last_mut()
        && last.fingerprint == diff.diff_fingerprint
    {
        last.last_seen = now.clone();
        return;
    }

    let already_seen = tracker
        .diff_history
        .iter()
        .any(|sample| sample.fingerprint == diff.diff_fingerprint);
    let sample = DiffFingerprintSample {
        fingerprint: diff.diff_fingerprint.clone(),
        first_seen: now.clone(),
        last_seen: now.clone(),
    };

    if !already_seen {
        let had_failure_state = has_failure_state(tracker);
        clear_failure_window(tracker);
        let had_oscillation = tracker
            .active_warnings
            .iter()
            .any(|warning| warning.kind == LoopWarningKind::OscillatingDiff);
        if had_oscillation {
            tracker
                .active_warnings
                .retain(|warning| warning.kind != LoopWarningKind::OscillatingDiff);
            tracker.diff_history.clear();
        }
        if had_failure_state || had_oscillation {
            counters.resets_on_progress = counters.resets_on_progress.saturating_add(1);
        }
        push_bounded(
            &mut tracker.diff_history,
            sample,
            config.max_history_per_attempt,
        );
        return;
    }

    push_bounded(
        &mut tracker.diff_history,
        sample,
        config.max_history_per_attempt,
    );

    let Some((pair, first_seen)) =
        detect_oscillation(&tracker.diff_history, config.oscillation_cycles)
    else {
        return;
    };

    if in_normal_wait {
        counters.suppressed_normal_waits = counters.suppressed_normal_waits.saturating_add(1);
        return;
    }

    record_oscillation_warning(tracker, pair, first_seen, config, now, counters);
}

fn record_oscillation_warning(
    tracker: &mut AttemptLoopState,
    pair: [String; 2],
    first_seen: Timestamp,
    config: LoopDetectionConfig,
    now: &Timestamp,
    counters: &mut LoopDetectionCounters,
) {
    let recent = recent_fingerprints(&tracker.diff_history);
    if let Some(existing) = tracker.active_warnings.iter_mut().find(|warning| {
        warning.kind == LoopWarningKind::OscillatingDiff
            && warning.alternating_fingerprints.as_ref() == Some(&pair)
    }) {
        existing.transitions = existing.transitions.saturating_add(1);
        existing.count = existing.transitions.div_euclid(2).max(existing.threshold);
        existing.last_seen = now.clone();
        existing.recent_fingerprints = recent;
        return;
    }

    tracker.episode_seq = tracker.episode_seq.saturating_add(1);
    let pattern = format!("{}:{}", pair[0], pair[1]);
    let episode_id = episode_digest(
        &tracker.subject_key,
        tracker.attempt,
        tracker.episode_seq,
        LoopWarningKind::OscillatingDiff,
        &pattern,
    );
    let initial_transitions = config.oscillation_cycles.saturating_mul(2);
    tracker.active_warnings.push(LoopWarning {
        episode_id,
        subject_key: tracker.subject_key.clone(),
        task: tracker.task.clone(),
        session: tracker.session.clone(),
        terminal_id: tracker.terminal_id.clone(),
        workspace_id: tracker.workspace_id.clone(),
        attempt: tracker.attempt,
        kind: LoopWarningKind::OscillatingDiff,
        error_class: None,
        count: config.oscillation_cycles,
        threshold: config.oscillation_cycles,
        transitions: initial_transitions,
        alternating_fingerprints: Some(pair),
        recent_fingerprints: recent,
        evidence_event_ids: Vec::new(),
        first_seen,
        last_seen: now.clone(),
        confirmed_incident: None,
    });
    counters.episodes_emitted = counters.episodes_emitted.saturating_add(1);
}

fn detect_oscillation(
    history: &[DiffFingerprintSample],
    cycles: u32,
) -> Option<([String; 2], Timestamp)> {
    let needed = (cycles as usize).saturating_mul(2);
    if needed < 4 || history.len() < needed {
        return None;
    }
    let start = history.len().saturating_sub(needed);
    let tail = history.get(start..)?;
    let first = tail.first()?;
    let second = tail.get(1)?;
    if first.fingerprint == second.fingerprint {
        return None;
    }
    for (idx, sample) in tail.iter().enumerate() {
        let expected = if idx.rem_euclid(2) == 0 {
            &first.fingerprint
        } else {
            &second.fingerprint
        };
        if &sample.fingerprint != expected {
            return None;
        }
    }
    let pair = if first.fingerprint < second.fingerprint {
        [first.fingerprint.clone(), second.fingerprint.clone()]
    } else {
        [second.fingerprint.clone(), first.fingerprint.clone()]
    };
    Some((pair, first.first_seen.clone()))
}

fn recent_fingerprints(history: &[DiffFingerprintSample]) -> Vec<String> {
    let start = history.len().saturating_sub(MAX_RECENT_FINGERPRINTS);
    history
        .get(start..)
        .unwrap_or_default()
        .iter()
        .map(|sample| sample.fingerprint.clone())
        .collect()
}
