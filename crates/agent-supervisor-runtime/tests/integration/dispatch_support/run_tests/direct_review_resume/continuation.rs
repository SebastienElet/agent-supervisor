use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_runtime::control;

use super::*;

#[test]
fn question_after_final_attempt_resumes_once_with_answer_and_reconciles_verdict() -> TestResult {
    let mut h = Harness::new(false)?;
    configure(&mut h)?;
    let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
    let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;

    let commented_source = source_with_options(&h, SHA, &["work-bot"], &["operator"])?;
    let after_comment = run_review_pass(&h, &commented_source, &disp, 34)?;
    assert!(after_comment.sent_decisions.is_empty());
    assert_eq!(prompts_sent(&disp).len(), 2);

    let answer = NonEmptyText::parse("Use label A (PR #7 comment #42)")?;
    control::continue_direct_review(&h.store, &id, &answer, &offset_ts(35)?)?;
    control::continue_direct_review(&h.store, &id, &answer, &offset_ts(36)?)?;

    let other_answer = NonEmptyText::parse("Use label B instead")?;
    assert!(
        control::continue_direct_review(&h.store, &id, &other_answer, &offset_ts(36)?).is_err()
    );

    disp.commands.pane_output.set(None);
    let resumed = run_review_pass(&h, &commented_source, &disp, 42)?;
    assert_eq!(resumed.sent_decisions.len(), 1);
    let continuation_id = resumed
        .sent_decisions
        .first()
        .cloned()
        .ok_or("continuation decision id")?;
    assert_ne!(continuation_id, id);

    let prompts = prompts_sent(&disp);
    assert_eq!(prompts.len(), 3);
    let resumed_prompt = prompts.last().ok_or("resumed prompt")?;
    assert!(resumed_prompt.contains("Review head"));
    assert!(resumed_prompt.contains("Use label A (PR #7 comment #42)"));
    assert!(resumed_prompt.contains("does not grant approval or merge authority"));

    let state = h.store.load_state()?.ok_or("state")?;
    let review = state
        .planning()
        .direct_reviews
        .values()
        .next()
        .ok_or("direct review")?;
    assert_eq!(review.attempts, 3);
    assert!(!review.verdict_observed);
    assert!(review.continuation.as_ref().is_some_and(|continuation| {
        continuation.consumed
            && continuation.decision_id == continuation_id
            && continuation.answer == answer
    }));

    control::continue_direct_review(&h.store, &id, &answer, &offset_ts(43)?)?;
    assert!(
        run_review_pass(&h, &commented_source, &disp, 44)?
            .sent_decisions
            .is_empty()
    );
    assert_eq!(prompts_sent(&disp).len(), 3);

    finish_session(&disp, 3);
    run_review_pass(&h, &commented_source, &disp, 46)?;
    publish_review_verdict(&disp, "work-bot", "2026-12-15T14:40:00Z");
    let source_after_verdict = source_with_options(&h, SHA, &[], &["operator"])?;
    assert!(
        run_review_pass(&h, &source_after_verdict, &disp, 54)?
            .sent_decisions
            .is_empty()
    );

    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .find_decision(&continuation_id)
            .ok_or("handled continuation")?
            .status(),
        DecisionStatus::Handled
    );
    assert!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .verdict_observed
    );
    assert_eq!(
        state
            .planning()
            .step_results
            .values()
            .find_map(|results| results.get("steps.ticket.review.result"))
            .map(String::as_str),
        Some("completed")
    );
    assert!(
        run_review_pass(&h, &commented_source, &disp, 66)?
            .sent_decisions
            .is_empty()
    );
    assert_eq!(prompts_sent(&disp).len(), 3);
    Ok(())
}
