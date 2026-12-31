use agent_supervisor_domain::EventId;
use agent_supervisor_store::{
    control,
    planning::DirectReview,
    store::{DeliveryChannel, HumanDecisionContext},
};

use super::*;

#[test]
fn direct_review_continuation_control_enforces_eligibility_and_idempotence()
-> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("review-continue-control")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let event: EventId =
        "github:SebastienElet/agent-supervisor#7:head=0123456789abcdef0123456789abcdef01234567"
            .parse()?;
    let id = DecisionId::parse("review-direct-1")?;
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    let decision = DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![event.clone()],
        text("Review requested")?,
        ts("2026-12-15T14:00:00Z")?,
    )?;
    state.insert_pending_decision(decision)?;
    state.mark_decision_sent_via(&id, ts("2026-12-15T14:01:00Z")?, DeliveryChannel::Direct)?;
    state.await_decision_human(
        &id,
        ts("2026-12-15T14:02:00Z")?,
        text(control::REVIEWER_QUESTION_WAIT_REASON)?,
    )?;
    state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: text("github:SebastienElet/agent-supervisor#7")?,
            question: Some(text("Use label A or B?")?),
            explicit: false,
        },
    )?;
    state.planning_mut().direct_reviews.insert(
        event.clone(),
        DirectReview {
            reviewer: "work-bot".to_owned(),
            attempts: 2,
            step_result: "steps.ticket.review.result".to_owned(),
            verdict_observed: false,
            recovery_attempts: 0,
            continuation: None,
            stopped: None,
            disposition: None,
        },
    );
    save_state_with_lock(&store, &state)?;

    let answer = text("Use label A (PR #7 comment #1)")?;
    assert_eq!(
        control::validate_direct_review_continuation_target(&store, &id)?,
        id
    );
    control::continue_direct_review(&store, &id, &answer, &ts("2026-12-15T14:05:00Z")?)?;
    control::continue_direct_review(&store, &id, &answer, &ts("2026-12-15T14:05:30Z")?)?;
    let other = text("Use label B")?;
    assert!(matches!(
        control::continue_direct_review(&store, &id, &other, &ts("2026-12-15T14:05:31Z")?),
        Err(StoreError::InvalidCombination { .. })
    ));

    let applied = control::apply(&mut state, store.paths(), &ts("2026-12-15T14:06:00Z")?)?;
    assert_eq!(applied, vec![id.clone()]);
    assert!(store.paths().review_continuation_path(&id).exists());
    control::acknowledge(store.paths(), &applied)?;
    assert!(!store.paths().review_continuation_path(&id).exists());

    assert_eq!(
        state.find_decision(&id).ok_or("source")?.status(),
        DecisionStatus::Obsolete
    );
    let review = state
        .planning()
        .direct_reviews
        .get(&event)
        .ok_or("direct review")?;
    assert_eq!(review.attempts, 2);
    let continuation = review.continuation.as_ref().ok_or("continuation")?;
    assert_eq!(continuation.source_decision_id, id);
    assert_eq!(continuation.answer, answer);
    assert!(!continuation.consumed);
    assert!(state.active_decision(&continuation.decision_id).is_some());

    save_state_with_lock(&store, &state)?;
    control::continue_direct_review(&store, &id, &answer, &ts("2026-12-15T14:07:00Z")?)?;
    assert!(!store.paths().review_continuation_path(&id).exists());
    Ok(())
}

#[test]
fn explicitly_stopped_direct_review_rejects_continuation() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::HerdrId;
    use agent_supervisor_store::planning::Execution;

    let temp = TempTestDir::new("review-stop-rejects-continue")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let event: EventId =
        "github:SebastienElet/agent-supervisor#9:head=0123456789abcdef0123456789abcdef01234567"
            .parse()?;
    let id = DecisionId::parse("review-direct-stop-1")?;
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![event.clone()],
        text("Review requested")?,
        ts("2026-12-15T14:00:00Z")?,
    )?)?;
    state.mark_decision_sent_via(&id, ts("2026-12-15T14:01:00Z")?, DeliveryChannel::Direct)?;
    state.await_decision_human(
        &id,
        ts("2026-12-15T14:02:00Z")?,
        text(control::REVIEWER_QUESTION_WAIT_REASON)?,
    )?;
    state.planning_mut().direct_reviews.insert(
        event,
        DirectReview {
            reviewer: "work-bot".to_owned(),
            attempts: 1,
            step_result: "steps.review.review.result".to_owned(),
            verdict_observed: false,
            recovery_attempts: 0,
            continuation: None,
            stopped: None,
            disposition: None,
        },
    );
    state.planning_mut().executions.insert(
        "pr:github:SebastienElet/agent-supervisor#9".to_owned(),
        Execution {
            profile: None,
            decision_id: id.to_string(),
            workflow: "review".to_owned(),
            step: "review".to_owned(),
            terminal_id: "term-1".to_owned(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: false,
            completion: None,
        },
    );
    state.record_direct_review_stop(
        &id,
        Some(&HerdrId::parse("term-1")?),
        ts("2026-12-15T14:03:00Z")?,
    )?;
    save_state_with_lock(&store, &state)?;

    let answer = text("Proceed anyway")?;
    assert!(matches!(
        control::continue_direct_review(&store, &id, &answer, &ts("2026-12-15T14:04:00Z")?),
        Err(StoreError::InvalidCombination { .. })
    ));
    Ok(())
}
