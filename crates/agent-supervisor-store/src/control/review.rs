mod target;

pub(crate) use target::validate_review_answer;
pub use target::{
    MAX_REVIEW_ANSWER_BYTES, REVIEWER_QUESTION_WAIT_REASON,
    validate_direct_review_continuation_target,
};

use std::fs;

use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};
use serde::{Deserialize, Serialize};

use crate::{
    atomic_fs::{self, ExclusivePublish},
    planning::DirectReviewContinuation,
    store::{DecisionId, DecisionRecord, MachineState, StatePaths, StateStore, StoreError},
};

use super::markers::{
    REQUEST_TEMP_PREFIX, acknowledge_markers, clear_ignored_marker, load_request_decision,
    parse_operator_reason, request_files, short_sha256_hex,
};
use target::{TargetResolution, is_eligible_parked_direct_review, resolve_target};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewContinuationRequest {
    answer: NonEmptyText,
    requested_at: Timestamp,
}

/// Records an explicit operator acknowledgment and answer for a parked direct review question,
/// authorizing one bounded continuation for the same pull request, head, and reviewing account.
///
/// Duplicate acknowledgments with the same answer are idempotent and do not create duplicate
/// dispatches.
///
/// # Errors
/// Returns [`StoreError`] when the answer is invalid, the decision is missing or ineligible, a
/// conflicting continuation request is already pending, or filesystem persistence fails.
pub fn continue_direct_review(
    store: &StateStore,
    id: &DecisionId,
    answer: &NonEmptyText,
    now: &Timestamp,
) -> Result<(), StoreError> {
    validate_review_answer(answer)?;
    let state = store
        .load_state()?
        .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?;
    let target_id = match resolve_target(&state, id, Some(answer))? {
        TargetResolution::Eligible(target_id) => target_id,
        TargetResolution::AlreadyAuthorized => return Ok(()),
    };
    let request = ReviewContinuationRequest {
        answer: answer.clone(),
        requested_at: now.clone(),
    };
    let payload = serde_json::to_vec(&request).map_err(|source| StoreError::InvalidJson {
        path: "review continuation request".to_owned(),
        source,
    })?;
    let dir = store.paths().review_continuations_dir();
    let target = store.paths().review_continuation_path(&target_id);
    match atomic_fs::publish_exclusive(&dir, REQUEST_TEMP_PREFIX, &target, &payload)? {
        ExclusivePublish::Published => {}
        ExclusivePublish::AlreadyExists => {
            let existing_raw = fs::read(&target).map_err(|source| {
                atomic_fs::io_err("read pending review continuation request", &target, source)
            })?;
            let existing: ReviewContinuationRequest = serde_json::from_slice(&existing_raw)
                .map_err(|source| StoreError::InvalidJson {
                    path: target.display().to_string(),
                    source,
                })?;
            if existing.answer == *answer {
                return Ok(());
            }
            return Err(StoreError::InvalidCombination {
                reason: "a different review continuation request is already pending",
            });
        }
    }
    clear_ignored_marker(store.paths(), &target_id)
}

pub(super) fn apply_review_continuations(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
    completed: &mut Vec<DecisionId>,
) -> Result<(), StoreError> {
    for path in request_files(&paths.review_continuations_dir())? {
        let (id, decision) = load_request_decision(state, &path)?;
        let raw = fs::read(&path).map_err(|source| {
            atomic_fs::io_err("read review continuation control marker", &path, source)
        })?;
        let request: ReviewContinuationRequest =
            serde_json::from_slice(&raw).map_err(|source| StoreError::InvalidJson {
                path: path.display().to_string(),
                source,
            })?;
        validate_review_answer(&request.answer)?;

        let [event @ EventId::PullRequestHead { .. }] = decision.event_ids() else {
            push_unique(completed, id);
            continue;
        };
        let event = event.clone();
        let review_ready = state
            .planning()
            .direct_reviews
            .get(&event)
            .is_some_and(|review| !review.verdict_observed && review.stopped.is_none());
        if !review_ready || !is_eligible_parked_direct_review(&decision) {
            push_unique(completed, id);
            continue;
        }

        let next_id = derive_continuation_id(&id, &request.answer)?;
        if state.find_decision(&next_id).is_none() {
            install_continuation_decision(
                state,
                &id,
                &decision,
                &event,
                next_id,
                request.answer,
                now,
            )?;
        }
        push_unique(completed, id);
    }
    Ok(())
}

fn install_continuation_decision(
    state: &mut MachineState,
    id: &DecisionId,
    decision: &DecisionRecord,
    event: &EventId,
    next_id: DecisionId,
    answer: NonEmptyText,
    now: &Timestamp,
) -> Result<(), StoreError> {
    let reason = parse_operator_reason(
        "Review question acknowledged by operator",
        "invalid operator reason",
    )?;
    state.mark_decision_obsolete(id, now.clone(), reason.clone())?;
    let question_ids: Vec<_> = state
        .decisions()
        .iter()
        .filter(|other| {
            other.kind().as_str() == "agent_question"
                && other.event_ids() == std::slice::from_ref(event)
        })
        .map(|other| other.id().clone())
        .collect();
    for question_id in question_ids {
        state.mark_decision_obsolete(&question_id, now.clone(), reason.clone())?;
    }
    let summary = parse_operator_reason(
        format!("Operator continued direct review: {}", decision.summary()),
        "invalid review continuation summary",
    )?;
    let mut next = DecisionRecord::new_pending(
        next_id.clone(),
        decision.kind().clone(),
        decision.event_ids().to_vec(),
        summary,
        now.clone(),
    )?;
    if let Some(origin_context) = decision.origin_context() {
        next.set_origin_context(origin_context.clone())?;
    }
    state.insert_pending_decision(next)?;
    if let Some(review) = state.planning_mut().direct_reviews.get_mut(event) {
        review.continuation = Some(DirectReviewContinuation {
            decision_id: next_id,
            source_decision_id: id.clone(),
            answer,
            authorized_at: now.clone(),
            consumed: false,
        });
    }
    Ok(())
}

pub(super) fn acknowledge_review_continuations(
    paths: &StatePaths,
    ids: &[DecisionId],
) -> Result<(), StoreError> {
    acknowledge_markers(
        &paths.review_continuations_dir(),
        ids,
        "check review continuation directory",
    )
}

fn push_unique(ids: &mut Vec<DecisionId>, id: DecisionId) {
    if !ids.contains(&id) {
        ids.push(id);
    }
}

fn derive_continuation_id(
    source_id: &DecisionId,
    answer: &NonEmptyText,
) -> Result<DecisionId, StoreError> {
    let hex = short_sha256_hex(&[
        source_id.as_str().as_bytes(),
        &[0],
        answer.as_str().as_bytes(),
    ]);
    DecisionId::parse(format!("review-continue-{hex}"))
}
