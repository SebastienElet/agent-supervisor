use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_runtime::control;

use super::*;

type ContinuedReview = (
    Harness,
    Source,
    agent_supervisor_store::store::DecisionId,
    WorkflowDispatcher<Commands>,
);

fn setup_continued_review() -> Result<ContinuedReview, Box<dyn std::error::Error>> {
    let mut h = Harness::new(false)?;
    configure(&mut h)?;
    let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
    let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;
    let answer = NonEmptyText::parse("Use label A")?;
    control::continue_direct_review(&h.store, &id, &answer, &offset_ts(34)?)?;
    disp.commands.pane_output.set(None);
    Ok((h, source, id, disp))
}

#[test]
fn stale_head_changed_reviewer_and_existing_verdict_reconcile_before_launch() -> TestResult {
    {
        let (h, _, id, disp) = setup_continued_review()?;
        let moved_head_source = source_with_options(&h, SHA_NEXT, &["work-bot"], &[])?;
        *disp.commands.pr_head.borrow_mut() = SHA_NEXT.to_owned();
        *disp.commands.local_head.borrow_mut() = Ok(SHA_NEXT.to_owned());
        let report = run_review_pass(&h, &moved_head_source, &disp, 42)?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state
                .find_decision(&id)
                .ok_or("old head decision")?
                .status(),
            DecisionStatus::Obsolete
        );
        assert!(
            !prompts_sent(&disp)
                .iter()
                .any(|prompt| prompt.contains("Use label A")),
            "stale head continuation must never be prompted"
        );
        assert!(
            !report
                .sent_decisions
                .iter()
                .any(|sent| sent.as_str().starts_with("review-continue-"))
        );
        assert!(!h.store.paths().review_continuation_path(&id).exists());
    }

    {
        let (mut h, _, _, disp) = setup_continued_review()?;
        let changed_config = set_reviewer(&mut h, "other-bot")?;
        let changed_reviewer_source = source_with_options(&h, SHA, &["other-bot"], &[])?;
        let disp = dispatch_support::harness::dispatcher_with(changed_config, disp.commands);
        let report = run_review_pass(&h, &changed_reviewer_source, &disp, 42)?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 2);
        let state = h.store.load_state()?.ok_or("state")?;
        let active_review = state
            .decisions()
            .iter()
            .find(|d| d.kind().as_str() == "review_requested")
            .ok_or("parked review")?;
        assert_eq!(active_review.status(), DecisionStatus::AwaitingHuman);
        assert!(
            active_review
                .transitions()
                .last()
                .and_then(|t| t.reason())
                .is_some_and(|r| r.as_str().contains("reviewing account changed"))
        );
    }

    {
        let (h, _, _, disp) = setup_continued_review()?;
        publish_review_verdict(&disp, "work-bot", "2026-12-15T14:40:00Z");
        let cleared_request_source = source_with_options(&h, SHA, &[], &[])?;
        let report = run_review_pass(&h, &cleared_request_source, &disp, 42)?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 2);
        let state = h.store.load_state()?.ok_or("state")?;
        assert!(
            state
                .planning()
                .direct_reviews
                .values()
                .next()
                .ok_or("direct review")?
                .verdict_observed
        );
        assert!(state.history().iter().any(|d| {
            d.id().as_str().starts_with("review-continue-") && d.status() == DecisionStatus::Handled
        }));
    }

    Ok(())
}

#[test]
fn plain_relaunch_does_not_bypass_exhausted_direct_review_limit_and_question_decision_target_works()
-> TestResult {
    {
        let mut h = Harness::new(false)?;
        configure(&mut h)?;
        let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
        let (id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;
        control::relaunch(&h.store, &id, &offset_ts(34)?)?;
        disp.commands.pane_output.set(None);
        let report = run_review_pass(&h, &source, &disp, 42)?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 2);
    }

    {
        let mut h = Harness::new(false)?;
        configure(&mut h)?;
        let source = source_with_options(&h, SHA, &["work-bot"], &[])?;
        let (review_id, disp) = reach_question_at_attempt_limit(&mut h, &source)?;
        let state = h.store.load_state()?.ok_or("state")?;
        let question_id = state
            .decisions()
            .iter()
            .find(|d| d.kind().as_str() == "agent_question")
            .ok_or("surfaced agent_question")?
            .id()
            .clone();
        let hostile_answer = NonEmptyText::parse("```` Use label A ```")?;
        control::continue_direct_review(&h.store, &question_id, &hostile_answer, &offset_ts(34)?)?;
        control::continue_direct_review(&h.store, &review_id, &hostile_answer, &offset_ts(35)?)?;

        disp.commands.pane_output.set(None);
        let resumed = run_review_pass(&h, &source, &disp, 42)?;
        assert_eq!(resumed.sent_decisions.len(), 1);
        let prompts = prompts_sent(&disp);
        assert_eq!(prompts.len(), 3);
        let last_prompt = prompts.last().ok_or("prompt")?;
        assert!(last_prompt.contains("`````text\n```` Use label A ```\n`````"));

        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state
                .find_decision(&question_id)
                .ok_or("question archived")?
                .status(),
            DecisionStatus::Obsolete
        );
    }
    Ok(())
}
