use super::*;
use agent_supervisor_domain::{EventId, NonEmptyText};
use agent_supervisor_store::{
    planning::DirectReview,
    store::{DecisionKind, DecisionRecord, DeliveryChannel, HumanDecisionContext},
};

fn seed_parked_direct_review(h: &Harness) -> Result<(), Box<dyn Error>> {
    let event: EventId =
        "github:acme-corp/service#7:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?;
    let id = DecisionId::parse("review-parked-1")?;
    let ts = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut state = h.store.load_state()?.ok_or("state")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![event.clone()],
        NonEmptyText::parse("Review requested")?,
        ts.clone(),
    )?)?;
    state.mark_decision_sent_via(&id, ts.clone(), DeliveryChannel::Direct)?;
    state.await_decision_human(
        &id,
        ts,
        NonEmptyText::parse(control::REVIEWER_QUESTION_WAIT_REASON)?,
    )?;
    state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("github:acme-corp/service#7")?,
            question: Some(NonEmptyText::parse("Use label A or B?")?),
            explicit: false,
        },
    )?;
    state.planning_mut().direct_reviews.insert(
        event,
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
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    Ok(())
}

#[test]
fn answer_review_action_persists_direct_review_continuation_via_top_interaction()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    seed_parked_direct_review(&h)?;

    let snapshot = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    let commands = Commands::default();
    let mut ui = super::super::super::interaction::Interaction::new(
        super::super::super::tui::View::Attention,
    );
    ui.refresh(&snapshot);
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

    ui.key(
        press(KeyCode::Char('A')),
        Some(&snapshot),
        &h.store,
        &h.args,
        &commands,
    );
    assert!(ui.message.contains("Type recorded answer"));
    ui.key(
        press(KeyCode::Esc),
        Some(&snapshot),
        &h.store,
        &h.args,
        &commands,
    );
    assert!(ui.message.contains("cancelled"));
    assert!(!h.root.join("review-continue/review-parked-1").exists());

    ui.key(
        press(KeyCode::Char('A')),
        Some(&snapshot),
        &h.store,
        &h.args,
        &commands,
    );
    for ch in "Use label A".chars() {
        ui.key(
            press(KeyCode::Char(ch)),
            Some(&snapshot),
            &h.store,
            &h.args,
            &commands,
        );
    }
    ui.key(
        press(KeyCode::Enter),
        Some(&snapshot),
        &h.store,
        &h.args,
        &commands,
    );
    assert!(ui.message.contains("Direct review continuation saved"));
    assert!(h.root.join("review-continue/review-parked-1").exists());

    let non_review = Target::default();
    assert!(
        perform(
            Action::AnswerReview,
            &h.store,
            &h.args,
            &non_review,
            &commands
        )
        .is_err()
    );
    Ok(())
}
