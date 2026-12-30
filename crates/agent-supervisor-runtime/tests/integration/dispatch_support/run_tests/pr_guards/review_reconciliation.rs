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

fn pr_source_at_head(
    h: &Harness,
    head: &str,
    requested: bool,
) -> Result<crate::dispatch::dispatch_support::harness::StaticAdapter, Box<dyn std::error::Error>> {
    let mut pr = serde_json::to_value(
        source(h, Some("develop"), "contributor", None, requested)?
            .0
            .pull_requests()
            .first()
            .ok_or("pull request")?,
    )?;
    *pr.get_mut("head_sha").ok_or("head_sha")? = serde_json::json!(head);
    super::super::review_support::github_source_with_pr(h, pr)
}

fn assert_descendant_review_settled_without_second_dispatch(
    h: &Harness,
    dispatcher: &WorkflowDispatcher<Commands>,
    head_b: &str,
    launch_event: &agent_supervisor_domain::EventId,
    event_b: &agent_supervisor_domain::EventId,
    work: &str,
    still_requested_on_b: bool,
) -> TestResult {
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        state
            .planning()
            .direct_reviews
            .get(launch_event)
            .is_some_and(|review| review.verdict_observed),
        "launch review must be settled (still_requested={still_requested_on_b})"
    );
    assert!(
        state
            .planning()
            .direct_reviews
            .get(event_b)
            .is_some_and(|review| review.verdict_observed),
        "descendant review head B must be marked observed (still_requested={still_requested_on_b})"
    );
    assert_eq!(
        state
            .planning()
            .step_results
            .get(work)
            .and_then(|steps| steps.get("steps.ticket.review.result"))
            .map(String::as_str),
        Some("completed"),
        "step result must be recorded (still_requested={still_requested_on_b})"
    );

    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    let source_b_requested = pr_source_at_head(h, head_b, true)?;
    let follow_up = run_review_pass(h, &source_b_requested, dispatcher, 22)?;
    let reloaded = h.store.load_state()?.ok_or("reloaded state")?;
    assert!(
        !follow_up.sent_decisions.iter().any(|sent| {
            reloaded
                .find_decision(sent)
                .is_some_and(|decision| decision.kind().as_str() == "review_requested")
        }),
        "must not dispatch a second review for B (still_requested={still_requested_on_b})"
    );
    assert!(
        !follow_up
            .plan
            .ok_or("follow-up plan")?
            .items
            .iter()
            .any(|item| item.candidate.kind == agent_supervisor_planning::CandidateKind::Review),
        "must not plan a second review for B (still_requested={still_requested_on_b})"
    );
    assert_eq!(
        super::super::review_support::prompts_sent(dispatcher)
            .iter()
            .filter(|prompt| prompt.contains("Review head"))
            .count(),
        1,
        "still_requested={still_requested_on_b}"
    );
    Ok(())
}

#[test]
fn descendant_head_verdict_settles_launch_review_and_prevents_second_review_for_b() -> TestResult {
    let head_b = "b".repeat(40);
    for still_requested_on_b in [false, true] {
        let mut h = Harness::new(false)?;
        configure(&mut h, "", Some("codex"))?;
        let source_a = source(&h, Some("develop"), "contributor", None, true)?;
        let launch_id = park_review(&mut h, &source_a, None)?;
        let pr_a = source_a.0.pull_requests().first().ok_or("pr A")?;
        let launch_event = pr_a.head_event_id();
        let work = format!("pr:{}", pr_a.key());
        h.save_state()?;

        let dispatcher = h.dispatcher()?;
        dispatcher.commands.has_agent.set(false);
        assert_eq!(
            run_review_pass(&h, &source_a, &dispatcher, 12)?.sent_decisions,
            std::slice::from_ref(&launch_id)
        );
        assert_eq!(dispatcher.commands.prompt_count(), 1);

        let source_b = pr_source_at_head(&h, &head_b, still_requested_on_b)?;
        let event_b = source_b
            .0
            .pull_requests()
            .first()
            .ok_or("pr B")?
            .head_event_id();
        *dispatcher.commands.pr_head.borrow_mut() = head_b.clone();
        *dispatcher.commands.local_head.borrow_mut() = Ok(head_b.clone());
        dispatcher
            .commands
            .ancestor_pairs
            .borrow_mut()
            .push((SHA.to_owned(), head_b.clone()));
        *dispatcher.commands.review_lookup.borrow_mut() = Ok(serde_json::json!([[{
            "user": {"id": 101, "login": "work-bot"},
            "state": "APPROVED",
            "commit_id": head_b,
            "submitted_at": "2026-12-15T14:15:00Z",
            "body": ""
        }]]));

        finish_session(&dispatcher, 1);
        run_review_pass(&h, &source_b, &dispatcher, 14)?;
        let confirmed = run_review_pass(&h, &source_b, &dispatcher, 20)?;
        assert!(
            confirmed.sent_decisions.is_empty(),
            "still_requested={still_requested_on_b}"
        );
        assert_descendant_review_settled_without_second_dispatch(
            &h,
            &dispatcher,
            &head_b,
            &launch_event,
            &event_b,
            &work,
            still_requested_on_b,
        )?;
    }
    Ok(())
}

#[test]
fn descendant_head_reconciliation_preserves_open_explicit_question_at_latest_stop() -> TestResult {
    let head_b = "b".repeat(40);
    let mut h = Harness::new(false)?;
    configure(&mut h, "", Some("codex"))?;
    let source_a = source(&h, Some("develop"), "contributor", None, true)?;
    let launch_id = park_review(&mut h, &source_a, None)?;
    let pr_a = source_a.0.pull_requests().first().ok_or("pr A")?;
    h.save_state()?;

    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source_a, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&launch_id)
    );

    let source_b = pr_source_at_head(&h, &head_b, false)?;
    *dispatcher.commands.pr_head.borrow_mut() = head_b.clone();
    *dispatcher.commands.local_head.borrow_mut() = Ok(head_b.clone());
    dispatcher
        .commands
        .ancestor_pairs
        .borrow_mut()
        .push((SHA.to_owned(), head_b.clone()));
    finish_session(&dispatcher, 1);
    run_review_pass(&h, &source_b, &dispatcher, 14)?;

    let question = NonEmptyText::parse("Should I merge now or wait for QA?")?;
    let question_id = agent_supervisor_store::store::DecisionId::parse("open-review-question")?;
    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    state.record_agent_question(&launch_id, question.clone())?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        question_id.clone(),
        DecisionKind::parse("agent_question")?,
        vec![pr_a.head_event_id()],
        NonEmptyText::parse("Agent requested an operator decision")?,
        minute_ts(14, 14)?,
    )?)?;
    state.set_decision_human_context(
        &question_id,
        agent_supervisor_store::store::HumanDecisionContext {
            work_id: NonEmptyText::parse(format!("pr:{}", pr_a.key()))?,
            question: Some(question),
            explicit: true,
        },
    )?;
    state.await_decision_human(
        &question_id,
        minute_ts(14, 14)?,
        NonEmptyText::parse("Waiting for operator")?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    *dispatcher.commands.review_lookup.borrow_mut() = Ok(serde_json::json!([[{
        "user": {"id": 101, "login": "work-bot"},
        "state": "APPROVED",
        "commit_id": head_b,
        "submitted_at": "2026-12-15T14:15:00Z",
        "body": ""
    }]]));
    run_review_pass(&h, &source_b, &dispatcher, 20)?;

    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .active_decision(&question_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::AwaitingHuman),
        "open explicit question at latest stop must remain active"
    );
    Ok(())
}

#[test]
fn rewritten_history_head_does_not_settle_launch_review() -> TestResult {
    let head_b = "b".repeat(40);
    let mut h = Harness::new(false)?;
    configure(&mut h, "", Some("codex"))?;
    let source_a = source(&h, Some("develop"), "contributor", None, true)?;
    let launch_id = park_review(&mut h, &source_a, None)?;
    let launch_event = source_a
        .0
        .pull_requests()
        .first()
        .ok_or("pr A")?
        .head_event_id();
    h.save_state()?;

    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source_a, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&launch_id)
    );

    let source_b = pr_source_at_head(&h, &head_b, false)?;
    *dispatcher.commands.pr_head.borrow_mut() = head_b.clone();
    *dispatcher.commands.local_head.borrow_mut() = Ok(head_b.clone());
    *dispatcher.commands.review_lookup.borrow_mut() = Ok(serde_json::json!([[{
        "user": {"id": 101, "login": "work-bot"},
        "state": "APPROVED",
        "commit_id": head_b,
        "submitted_at": "2026-12-15T14:15:00Z",
        "body": ""
    }]]));

    finish_session(&dispatcher, 1);
    run_review_pass(&h, &source_b, &dispatcher, 14)?;
    run_review_pass(&h, &source_b, &dispatcher, 20)?;

    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        !state
            .planning()
            .direct_reviews
            .get(&launch_event)
            .ok_or("launch review")?
            .verdict_observed
    );
    Ok(())
}
