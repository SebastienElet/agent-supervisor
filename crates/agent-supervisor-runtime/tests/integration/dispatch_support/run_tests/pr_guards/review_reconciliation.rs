use crate::dispatch::dispatch_support::minute_ts;
use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_store::{
    derive_decision_id,
    store::{DecisionKind, DecisionRecord},
};

use super::*;

#[test]
fn previous_direct_review_completion_is_reconciled_after_reload() -> TestResult {
    for published in [false, true] {
        let mut h = Harness::new(false)?;
        configure(&mut h, "", Some("codex"))?;
        let source = source(&h, Some("develop"), "contributor", None, true)?;
        let pr = source.0.pull_requests().first().ok_or("pull request")?;
        let kind = DecisionKind::parse("review_requested")?;
        let event = pr.head_event_id();
        let id = derive_decision_id(&kind, std::slice::from_ref(&event))?;
        h.state
            .insert_pending_decision(DecisionRecord::new_pending(
                id.clone(),
                kind,
                vec![event],
                NonEmptyText::parse("Review requested")?,
                now()?,
            )?)?;
        h.state.mark_direct_decision_completed(
            &id,
            now()?,
            NonEmptyText::parse("Workflow step completed")?,
        )?;
        let work = format!("pr:{}", pr.key());
        let step = "steps.ticket.review.result";
        h.state
            .planning_mut()
            .step_results
            .entry(work.clone())
            .or_default()
            .insert(step.to_owned(), "completed".to_owned());
        h.save_state()?;
        let dispatcher = h.dispatcher()?;
        dispatcher.commands.has_agent.set(false);
        if published {
            publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:13:00Z");
        }

        let report = run_review_pass(&h, &source, &dispatcher, 12)?;
        let state = h.store.load_state()?.ok_or("state")?;
        let results = state
            .planning()
            .step_results
            .get(&work)
            .ok_or("review step results")?;
        if published {
            assert!(!report.sent_decisions.iter().any(|sent| {
                state
                    .find_decision(sent)
                    .is_some_and(|decision| decision.kind().as_str() == "review_requested")
            }));
            assert_eq!(results.get(step).map(String::as_str), Some("completed"));
        } else {
            assert_eq!(report.sent_decisions.len(), 1);
            assert_ne!(report.sent_decisions.first(), Some(&id));
            assert!(!results.contains_key(step));
            assert_eq!(
                state
                    .planning()
                    .direct_reviews
                    .values()
                    .next()
                    .ok_or("attempt budget")?
                    .attempts,
                2
            );
        }
        assert!(
            run_review_pass(&h, &source, &dispatcher, 14)?
                .sent_decisions
                .is_empty()
        );
    }
    Ok(())
}

#[test]
fn changes_requested_verdict_on_reviewed_head_retires_active_reviewer_question() -> TestResult {
    let mut h = Harness::new(false)?;
    configure(&mut h, "", Some("codex"))?;
    let requested_source = source(&h, Some("develop"), "contributor", None, true)?;
    let id = park_review(&mut h, &requested_source, None)?;
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &requested_source, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&id)
    );

    let pr = requested_source
        .0
        .pull_requests()
        .first()
        .ok_or("pull request")?;
    let question = NonEmptyText::parse("Should we block on this missing test?")?;
    let question_id = agent_supervisor_store::store::DecisionId::parse("reviewer-question-1")?;
    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    state.record_agent_question(&id, question.clone())?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        question_id.clone(),
        DecisionKind::parse("agent_question")?,
        vec![pr.head_event_id()],
        NonEmptyText::parse("Agent requested an operator decision")?,
        minute_ts(14, 13)?,
    )?)?;
    state.set_decision_human_context(
        &question_id,
        agent_supervisor_store::store::HumanDecisionContext {
            work_id: NonEmptyText::parse(format!("pr:{}", pr.key()))?,
            question: Some(question.clone()),
            explicit: true,
        },
    )?;
    state.await_decision_human(
        &question_id,
        minute_ts(14, 13)?,
        NonEmptyText::parse("Waiting for operator")?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    finish_session(&dispatcher, 1);
    run_review_pass(&h, &requested_source, &dispatcher, 14)?;
    *dispatcher.commands.review_lookup.borrow_mut() = Ok(json!([[{
        "state": "CHANGES_REQUESTED",
        "commit_id": SHA,
        "submitted_at": "2026-12-15T14:15:00Z",
        "body": "Please add regression coverage",
        "user": {"login": "work-bot", "id": 1001}
    }]]));
    let source_without_request = source(&h, Some("develop"), "contributor", None, false)?;
    run_review_pass(&h, &source_without_request, &dispatcher, 20)?;

    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.find_decision(&id).ok_or("review decision")?.status(),
        DecisionStatus::Handled
    );
    assert!(state.active_decision(&question_id).is_none());
    let archived = state
        .historical_decision(&question_id)
        .ok_or("archived question")?;
    assert_eq!(archived.status(), DecisionStatus::Obsolete);
    assert_eq!(
        archived
            .human_context()
            .and_then(|context| context.question.as_ref()),
        Some(&question)
    );
    Ok(())
}
