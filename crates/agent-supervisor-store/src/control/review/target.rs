use agent_supervisor_domain::{EventId, NonEmptyText};

use crate::store::{
    DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState, StateStore,
    StoreError,
};

pub const MAX_REVIEW_ANSWER_BYTES: usize = 2048;
pub const REVIEWER_QUESTION_WAIT_REASON: &str =
    "Review verdict missing while an operator answer is pending";

pub(super) enum TargetResolution {
    Eligible(DecisionId),
    AlreadyAuthorized,
}

/// Validates an operator answer or discussion reference for a direct review continuation.
///
/// # Errors
/// Returns [`StoreError::InvalidField`] if the answer exceeds the byte bound or contains raw
/// control characters.
pub(crate) fn validate_review_answer(answer: &NonEmptyText) -> Result<(), StoreError> {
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

pub(super) fn resolve_target(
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
    if review.stopped.is_some() {
        return Err(StoreError::InvalidCombination {
            reason: "direct review has an explicit stop recorded",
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

pub(super) fn is_eligible_parked_direct_review(decision: &DecisionRecord) -> bool {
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
