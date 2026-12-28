use std::{fmt::Write as _, fs, io};

use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp, sha256};
use serde::{Deserialize, Serialize};

use crate::{
    atomic_fs::{self, ExclusivePublish},
    planning::DirectReviewContinuation,
    store::{
        DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState, StatePaths,
        StateStore, StoreError,
    },
};

use super::{REQUEST_TEMP_PREFIX, request_files};

pub const MAX_REVIEW_ANSWER_BYTES: usize = 2048;
pub const REVIEWER_QUESTION_WAIT_REASON: &str =
    "Review verdict missing while an operator answer is pending";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewContinuationRequest {
    answer: NonEmptyText,
    requested_at: Timestamp,
}

enum TargetResolution {
    Eligible(DecisionId),
    AlreadyAuthorized,
}

/// Validates an operator answer or discussion reference for a direct review continuation.
///
/// # Errors
/// Returns [`StoreError::InvalidField`] if the answer exceeds the byte bound or contains raw
/// control characters.
pub fn validate_review_answer(answer: &NonEmptyText) -> Result<(), StoreError> {
    let raw = answer.as_str();
    if raw.len() > MAX_REVIEW_ANSWER_BYTES {
        return Err(StoreError::InvalidField {
            field: "answer",
            reason: "review continuation answer exceeds 2048-byte bound",
        });
    }
    if raw
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return Err(StoreError::InvalidField {
            field: "answer",
            reason: "review continuation answer cannot contain control characters",
        });
    }
    Ok(())
}

/// Verifies that `id` references a parked direct review question eligible for operator
/// continuation and returns the canonical `review_requested` decision identifier.
///
/// # Errors
/// Returns [`StoreError`] when state is unavailable, the decision does not exist, or the decision
/// is not an active parked direct review awaiting an operator answer.
pub fn validate_direct_review_continuation_target(
    store: &StateStore,
    id: &DecisionId,
) -> Result<DecisionId, StoreError> {
    let state = store
        .load_state()?
        .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?;
    match resolve_target(&state, id, None)? {
        TargetResolution::Eligible(target_id) => Ok(target_id),
        TargetResolution::AlreadyAuthorized => Err(StoreError::InvalidCombination {
            reason: "direct review continuation is already authorized",
        }),
    }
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
    let ignored_path = store.paths().ignored_path(&target_id);
    match fs::remove_file(&ignored_path) {
        Ok(()) => {
            atomic_fs::sync_dir(&store.paths().ignored_dir())?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => {
            Err(atomic_fs::io_err("remove ignored control marker", &ignored_path, source).into())
        }
    }
}

pub(super) fn apply_review_continuations(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
    completed: &mut Vec<DecisionId>,
) -> Result<(), StoreError> {
    for path in request_files(&paths.review_continuations_dir())? {
        let id = DecisionId::parse(
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default(),
        )?;
        let Some(decision) = state.find_decision(&id).cloned() else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        let raw = fs::read(&path).map_err(|source| {
            atomic_fs::io_err("read review continuation control marker", &path, source)
        })?;
        let request: ReviewContinuationRequest =
            serde_json::from_slice(&raw).map_err(|source| StoreError::InvalidJson {
                path: path.display().to_string(),
                source,
            })?;
        validate_review_answer(&request.answer)?;

        let Some([event @ EventId::PullRequestHead { .. }]) = Some(decision.event_ids()) else {
            push_unique(completed, id);
            continue;
        };
        let event = event.clone();
        let review_ready = state
            .planning()
            .direct_reviews
            .get(&event)
            .is_some_and(|review| !review.verdict_observed);
        if !review_ready || !is_eligible_parked_direct_review(&decision) {
            push_unique(completed, id);
            continue;
        }

        let next_id = derive_continuation_id(&id, &request.answer)?;
        if state.find_decision(&next_id).is_none() {
            let reason =
                NonEmptyText::parse("Review question acknowledged by operator").map_err(|_| {
                    StoreError::InvalidField {
                        field: "reason",
                        reason: "invalid operator reason",
                    }
                })?;
            state.mark_decision_obsolete(&id, now.clone(), reason.clone())?;
            let question_ids: Vec<_> = state
                .decisions()
                .iter()
                .filter(|other| {
                    other.kind().as_str() == "agent_question"
                        && other.event_ids() == std::slice::from_ref(&event)
                })
                .map(|other| other.id().clone())
                .collect();
            for question_id in question_ids {
                state.mark_decision_obsolete(&question_id, now.clone(), reason.clone())?;
            }
            let mut next = DecisionRecord::new_pending(
                next_id.clone(),
                decision.kind().clone(),
                decision.event_ids().to_vec(),
                NonEmptyText::parse(format!(
                    "Operator continued direct review: {}",
                    decision.summary()
                ))
                .map_err(|_| StoreError::InvalidField {
                    field: "reason",
                    reason: "invalid review continuation summary",
                })?,
                now.clone(),
            )?;
            if let Some(origin_context) = decision.origin_context() {
                next.set_origin_context(origin_context.clone())?;
            }
            state.insert_pending_decision(next)?;
            if let Some(review) = state.planning_mut().direct_reviews.get_mut(&event) {
                review.continuation = Some(DirectReviewContinuation {
                    decision_id: next_id,
                    source_decision_id: id.clone(),
                    answer: request.answer,
                    authorized_at: now.clone(),
                    consumed: false,
                });
            }
        }
        push_unique(completed, id);
    }
    Ok(())
}

pub(super) fn acknowledge_review_continuations(
    paths: &StatePaths,
    ids: &[DecisionId],
) -> Result<(), StoreError> {
    let dir = paths.review_continuations_dir();
    if !dir
        .try_exists()
        .map_err(|source| atomic_fs::io_err("check review continuation directory", &dir, source))?
    {
        return Ok(());
    }
    for id in ids {
        atomic_fs::remove_file_if_present(&paths.review_continuation_path(id))?;
    }
    atomic_fs::sync_dir(&dir)?;
    Ok(())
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
    let mut hash_input = source_id.as_str().as_bytes().to_vec();
    hash_input.push(0);
    hash_input.extend_from_slice(answer.as_str().as_bytes());
    let hash = sha256(&hash_input);
    let hex = hash
        .iter()
        .take(16)
        .fold(String::new(), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        });
    DecisionId::parse(format!("review-continue-{hex}"))
}

fn resolve_target(
    state: &MachineState,
    id: &DecisionId,
    answer: Option<&NonEmptyText>,
) -> Result<TargetResolution, StoreError> {
    let decision = state
        .find_decision(id)
        .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?;
    let [event @ EventId::PullRequestHead { .. }] = decision.event_ids() else {
        return Err(StoreError::InvalidCombination {
            reason: "direct review continuation requires a pull request head decision",
        });
    };
    let review =
        state
            .planning()
            .direct_reviews
            .get(event)
            .ok_or(StoreError::InvalidCombination {
                reason: "decision has no tracked direct review state",
            })?;
    if let (Some(existing), Some(provided)) = (&review.continuation, answer)
        && existing.answer == *provided
        && (existing.source_decision_id == *id
            || (existing.decision_id == *id && !existing.consumed)
            || (decision.kind().as_str() == "agent_question" && decision.status().is_terminal()))
    {
        return Ok(TargetResolution::AlreadyAuthorized);
    }
    if review.verdict_observed {
        return Err(StoreError::InvalidCombination {
            reason: "direct review verdict is already observed",
        });
    }
    let target = match decision.kind().as_str() {
        "review_requested" => state.active_decision(id),
        "agent_question" => state.decisions().iter().find(|candidate| {
            candidate.kind().as_str() == "review_requested"
                && candidate.event_ids() == std::slice::from_ref(event)
        }),
        _ => None,
    }
    .ok_or(StoreError::InvalidCombination {
        reason: "only an active parked direct review question may be continued",
    })?;
    if !is_eligible_parked_direct_review(target) {
        return Err(StoreError::InvalidCombination {
            reason: "direct review is not awaiting an operator answer",
        });
    }
    Ok(TargetResolution::Eligible(target.id().clone()))
}

fn is_eligible_parked_direct_review(decision: &DecisionRecord) -> bool {
    decision.kind().as_str() == "review_requested"
        && decision.status() == DecisionStatus::AwaitingHuman
        && decision.delivery_channel() == Some(DeliveryChannel::Direct)
        && (decision
            .human_context()
            .is_some_and(|context| context.question.is_some())
            || decision
                .transitions()
                .last()
                .and_then(|transition| transition.reason())
                .is_some_and(|reason| reason.as_str() == REVIEWER_QUESTION_WAIT_REASON))
}
