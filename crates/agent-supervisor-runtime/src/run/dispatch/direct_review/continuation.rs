use agent_supervisor_domain::{EventId, Timestamp};
use agent_supervisor_store::{
    derive_decision_id,
    store::{DecisionKind, DecisionRecord, DecisionStatus, MachineState},
};

use crate::run::{RunError, human};

use super::{LEGACY_COMPLETION, has_final_reason, is_delivered_direct_review, note};

pub(in crate::run) fn is_direct_review_continuation(
    state: &MachineState,
    decision: &DecisionRecord,
) -> bool {
    let [event @ EventId::PullRequestHead { .. }] = decision.event_ids() else {
        return false;
    };
    is_authorized_continuation(state, event, decision)
}

pub(super) fn is_authorized_continuation(
    state: &MachineState,
    event: &EventId,
    decision: &DecisionRecord,
) -> bool {
    decision.kind().as_str() == human::REVIEW_REQUESTED
        && decision.status() == DecisionStatus::Pending
        && state
            .planning()
            .direct_reviews
            .get(event)
            .and_then(|review| review.continuation.as_ref())
            .is_some_and(|continuation| {
                !continuation.consumed && continuation.decision_id == *decision.id()
            })
}

pub(in crate::run::dispatch) fn append_continuation_note(
    state: &MachineState,
    decision: Option<&DecisionRecord>,
    prompt: &mut String,
) {
    let Some(decision) = decision else {
        return;
    };
    let [event @ EventId::PullRequestHead { .. }] = decision.event_ids() else {
        return;
    };
    let Some(continuation) = state
        .planning()
        .direct_reviews
        .get(event)
        .and_then(|review| review.continuation.as_ref())
        .filter(|continuation| {
            !continuation.consumed && continuation.decision_id == *decision.id()
        })
    else {
        return;
    };
    let answer = continuation.answer.as_str();
    let longest = answer
        .split(|ch| ch != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    prompt.push_str(
        "\n\nOperator acknowledgment for this direct review continuation (same pull request, head, and reviewing account; does not grant approval or merge authority):\n",
    );
    prompt.push_str(&fence);
    prompt.push_str("text\n");
    prompt.push_str(answer);
    prompt.push('\n');
    prompt.push_str(&fence);
    prompt.push('\n');
}

pub(super) fn legacy_review<'a>(
    state: &'a MachineState,
    event: &EventId,
) -> Option<&'a DecisionRecord> {
    state.history().iter().rev().find(|previous| {
        is_delivered_direct_review(previous)
            && previous.status() == DecisionStatus::Handled
            && previous.event_ids() == std::slice::from_ref(event)
            && has_final_reason(previous, &[LEGACY_COMPLETION])
    })
}

pub(super) fn recheck_legacy_review(
    state: &mut MachineState,
    previous: &DecisionRecord,
    work: &str,
    step_result: &str,
    now: &Timestamp,
) -> Result<Option<DecisionRecord>, RunError> {
    let kind = DecisionKind::parse("review_recheck").map_err(RunError::Store)?;
    let id = derive_decision_id(&kind, previous.event_ids()).map_err(RunError::Store)?;
    if state.find_decision(&id).is_some() {
        return Ok(None);
    }
    let recheck = DecisionRecord::new_pending(
        id,
        previous.kind().clone(),
        previous.event_ids().to_vec(),
        note("Previously completed review has no verified verdict")?,
        now.clone(),
    )
    .map_err(RunError::Store)?;
    state
        .insert_pending_decision(recheck.clone())
        .map_err(RunError::Store)?;
    if let Some(results) = state.planning_mut().step_results.get_mut(work) {
        results.remove(step_result);
    }
    Ok(Some(recheck))
}
