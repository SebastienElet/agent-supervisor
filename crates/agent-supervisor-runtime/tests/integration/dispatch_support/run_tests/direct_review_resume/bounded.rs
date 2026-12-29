use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::control;

use super::*;

#[test]
fn resumed_turn_without_verdict_stays_visibly_incomplete_and_bounded() -> TestResult {
    let mut h = Harness::new(false)?;
    configure(&mut h)?;
    let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
    let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;

    let answer = NonEmptyText::parse("Use label A")?;
    control::continue_direct_review(&h.store, &id, &answer, &offset_ts(34)?)?;
    disp.commands.pane_output.set(None);

    let resumed = run_review_pass(&h, &source, &disp, 42)?;
    let continuation_id = resumed
        .sent_decisions
        .first()
        .cloned()
        .ok_or("continuation decision")?;
    assert_eq!(prompts_sent(&disp).len(), 3);

    finish_session(&disp, 3);
    run_review_pass(&h, &source, &disp, 44)?;
    let incomplete = run_review_pass(&h, &source, &disp, 52)?;
    assert!(incomplete.sent_decisions.is_empty());
    let plan = incomplete.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert!(plan.items.iter().any(|item| {
        item.candidate.id == continuation_id.as_str() && item.reason == Reason::ReviewVerdictHuman
    }));

    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .active_decision(&continuation_id)
            .ok_or("incomplete continuation")?
            .status(),
        DecisionStatus::AwaitingHuman
    );
    assert!(
        !state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .verdict_observed
    );
    assert!(
        state
            .planning()
            .step_results
            .values()
            .all(|results| !results.contains_key("steps.ticket.review.result"))
    );

    assert!(
        run_review_pass(&h, &source, &disp, 64)?
            .sent_decisions
            .is_empty()
    );
    assert_eq!(prompts_sent(&disp).len(), 3);
    assert!(
        control::continue_direct_review(&h.store, &continuation_id, &answer, &offset_ts(65)?)
            .is_err()
    );
    Ok(())
}
