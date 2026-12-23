use agent_supervisor_domain::{NativeEventId, SafeErrorClass, SessionEventKind, Timestamp};
use agent_supervisor_store::{
    loop_detection::{
        AttemptLoopState, FailureEvidence, LoopDetectionConfig, LoopDetectionCounters, LoopWarning,
        LoopWarningKind,
    },
    session_events::StoredSessionEvent,
};

use super::evaluate::{SubjectSignals, episode_digest, push_bounded, reset_for_new_attempt};

pub(super) fn apply_session_events(
    tracker: &mut AttemptLoopState,
    subject: &SubjectSignals,
    config: LoopDetectionConfig,
    now: &Timestamp,
    counters: &mut LoopDetectionCounters,
) {
    for event in &subject.new_events {
        if event.attempt > tracker.attempt {
            reset_for_new_attempt(tracker, event.attempt, counters);
        } else if event.attempt < tracker.attempt {
            continue;
        }

        match event.kind {
            SessionEventKind::ApiError => {
                counters.suppressed_provider_outages =
                    counters.suppressed_provider_outages.saturating_add(1);
            }
            SessionEventKind::PermissionWait => {
                counters.suppressed_normal_waits =
                    counters.suppressed_normal_waits.saturating_add(1);
            }
            SessionEventKind::Start | SessionEventKind::Stop => {}
            SessionEventKind::ToolFailure => {
                if is_provider_error_class(event.error_class) {
                    counters.suppressed_provider_outages =
                        counters.suppressed_provider_outages.saturating_add(1);
                    continue;
                }
                if subject.in_normal_wait {
                    counters.suppressed_normal_waits =
                        counters.suppressed_normal_waits.saturating_add(1);
                    continue;
                }
                record_tool_failure(tracker, event, config, now, counters);
            }
        }
    }
}

fn record_tool_failure(
    tracker: &mut AttemptLoopState,
    event: &StoredSessionEvent,
    config: LoopDetectionConfig,
    now: &Timestamp,
    counters: &mut LoopDetectionCounters,
) {
    push_bounded(
        &mut tracker.failure_window,
        FailureEvidence {
            event_id: event.event_id.clone(),
            error_class: event.error_class,
            timestamp: event.timestamp.clone(),
        },
        config.max_history_per_attempt,
    );
    let count = tracker
        .failure_counts
        .entry(event.error_class)
        .and_modify(|value| *value = value.saturating_add(1))
        .or_insert(1);
    let observed_count = *count;
    if observed_count < config.repeated_failure_threshold {
        return;
    }

    let evidence_ids: Vec<NativeEventId> = tracker
        .failure_window
        .iter()
        .filter(|entry| entry.error_class == event.error_class)
        .map(|entry| entry.event_id.clone())
        .collect();

    if let Some(existing) = tracker.active_warnings.iter_mut().find(|warning| {
        warning.kind == LoopWarningKind::RepeatedToolFailure
            && warning.error_class == Some(event.error_class)
    }) {
        existing.count = observed_count;
        existing.last_seen = now.clone();
        existing.evidence_event_ids = evidence_ids;
        return;
    }

    tracker.episode_seq = tracker.episode_seq.saturating_add(1);
    let episode_id = episode_digest(
        &tracker.subject_key,
        tracker.attempt,
        tracker.episode_seq,
        LoopWarningKind::RepeatedToolFailure,
        event.error_class.as_str(),
    );
    tracker.active_warnings.push(LoopWarning {
        episode_id,
        subject_key: tracker.subject_key.clone(),
        task: tracker.task.clone(),
        session: tracker.session.clone(),
        terminal_id: tracker.terminal_id.clone(),
        workspace_id: tracker.workspace_id.clone(),
        attempt: tracker.attempt,
        kind: LoopWarningKind::RepeatedToolFailure,
        error_class: Some(event.error_class),
        count: observed_count,
        threshold: config.repeated_failure_threshold,
        transitions: 0,
        alternating_fingerprints: None,
        recent_fingerprints: Vec::new(),
        evidence_event_ids: evidence_ids,
        first_seen: now.clone(),
        last_seen: now.clone(),
        confirmed_incident: None,
    });
    counters.episodes_emitted = counters.episodes_emitted.saturating_add(1);
}

const fn is_provider_error_class(error_class: SafeErrorClass) -> bool {
    matches!(
        error_class,
        SafeErrorClass::ProviderOutage
            | SafeErrorClass::RateLimit
            | SafeErrorClass::AuthenticationFailed
            | SafeErrorClass::BillingError
            | SafeErrorClass::ModelNotFound
    )
}
