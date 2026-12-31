use agent_supervisor_domain::{AdapterId, AdapterResult, AdapterResultInput, NonEmptyText};
use agent_supervisor_planning::Reason;
use agent_supervisor_store::store::DecisionId;
use serde_json::json;

use super::*;

const UNCERTAIN_SUBMISSION_REASON: &str =
    "Review verdict missing after an unverified direct submission";

type ParkedUnverifiedReview = (Harness, Source, DecisionId, WorkflowDispatcher<Commands>);

fn review_only_source(h: &Harness) -> Result<Source, Box<dyn std::error::Error>> {
    let mut adapter: AdapterResultInput = serde_json::from_value(serde_json::to_value(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?,
    )?)?;
    adapter.tickets.clear();
    adapter.pull_requests = vec![serde_json::from_value(json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": "Improve behavior",
        "state": "open",
        "is_draft": false,
        "head_sha": SHA,
        "author": "contributor",
        "source_branch": "issue-1-workflow",
        "destination_branch": "develop",
        "updated_at": now()?.as_str(),
        "ci_runs": [],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": [],
        "requested_reviewers": ["work-bot"],
    }))?];
    Ok(Source(AdapterResult::new(adapter)?))
}

fn park_unverified_review_submission() -> Result<ParkedUnverifiedReview, Box<dyn std::error::Error>>
{
    let mut h = Harness::new(false)?;
    configure(&mut h)?;
    let source = review_only_source(&h)?;
    let id = park_review_decision(&mut h, &source, None, false)?;
    h.save_state()?;

    let disp = h.dispatcher()?;
    disp.commands.exists.set(false);
    disp.commands.has_agent.set(false);
    disp.commands.start_effective.set(false);

    let first = run_review_pass(&h, &source, &disp, 10)?;
    assert!(first.sent_decisions.is_empty());
    assert!(
        first
            .partial_errors
            .iter()
            .any(|err| err.message().as_str().contains("start remains unverified")),
        "{:?}",
        first.partial_errors
    );
    assert_eq!(prompts_sent(&disp).len(), 1);
    assert_eq!(disp.commands.start_count(), 1);

    let state = h
        .store
        .load_state()?
        .ok_or("state after unverified start")?;
    let decision = state.active_decision(&id).ok_or("unverified decision")?;
    assert_eq!(decision.status(), DecisionStatus::Pending);
    assert!(decision.has_unverified_direct_submission());
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .attempts,
        1
    );

    let still_open = run_review_pass(&h, &source, &disp, 12)?;
    assert!(still_open.sent_decisions.is_empty());
    assert_eq!(prompts_sent(&disp).len(), 1);

    disp.commands.exists.set(false);
    disp.commands.has_agent.set(false);
    let parked = run_review_pass(&h, &source, &disp, 14)?;
    assert!(parked.sent_decisions.is_empty());
    assert_eq!(prompts_sent(&disp).len(), 1);
    let plan = parked.plan.ok_or("parked plan")?;
    assert!(plan.items.iter().any(|item| {
        item.candidate.id == id.as_str() && item.reason == Reason::ReviewVerdictHuman
    }));

    let state = h.store.load_state()?.ok_or("state after park")?;
    let decision = state.active_decision(&id).ok_or("parked decision")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    assert!(!decision.has_unverified_direct_submission());
    assert_eq!(
        decision
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .map(NonEmptyText::as_str),
        Some(UNCERTAIN_SUBMISSION_REASON)
    );
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .attempts,
        1
    );

    Ok((h, source, id, disp))
}

#[test]
fn parked_unverified_submission_retries_once_when_no_live_session_exists() -> TestResult {
    let (h, source, id, disp) = park_unverified_review_submission()?;
    disp.commands.start_effective.set(true);

    let retried = run_review_pass(&h, &source, &disp, 16)?;
    assert_eq!(retried.sent_decisions, vec![id.clone()]);
    assert_eq!(prompts_sent(&disp).len(), 2);
    assert_eq!(disp.commands.start_count(), 2);

    let state = h.store.load_state()?.ok_or("state after retry")?;
    let decision = state.active_decision(&id).ok_or("retried decision")?;
    assert_eq!(decision.status(), DecisionStatus::Sent);
    assert!(!decision.has_unverified_direct_submission());
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .attempts,
        2
    );

    let while_working = run_review_pass(&h, &source, &disp, 18)?;
    assert!(while_working.sent_decisions.is_empty());
    assert_eq!(prompts_sent(&disp).len(), 2);
    Ok(())
}

#[test]
fn parked_unverified_submission_stays_parked_while_live_session_exists() -> TestResult {
    let (h, source, id, disp) = park_unverified_review_submission()?;
    disp.commands.exists.set(true);
    disp.commands.has_agent.set(true);
    "idle".clone_into(&mut disp.commands.status.borrow_mut());
    disp.commands.start_effective.set(true);

    for minutes in [16, 18] {
        let pass = run_review_pass(&h, &source, &disp, minutes)?;
        assert!(pass.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 1);
        assert_eq!(disp.commands.start_count(), 1);
        let plan = pass.plan.ok_or("plan with live session")?;
        assert!(plan.items.iter().any(|item| {
            item.candidate.id == id.as_str() && item.reason == Reason::ReviewVerdictHuman
        }));
    }

    let state = h.store.load_state()?.ok_or("state with live session")?;
    let decision = state.active_decision(&id).ok_or("still parked decision")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    assert_eq!(
        decision
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .map(NonEmptyText::as_str),
        Some(UNCERTAIN_SUBMISSION_REASON)
    );
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .attempts,
        1
    );

    disp.commands.exists.set(false);
    disp.commands.has_agent.set(false);
    let retried = run_review_pass(&h, &source, &disp, 20)?;
    assert_eq!(retried.sent_decisions, vec![id]);
    assert_eq!(prompts_sent(&disp).len(), 2);
    assert_eq!(disp.commands.start_count(), 2);
    Ok(())
}

#[test]
fn unverified_retry_parks_again_without_third_dispatch() -> TestResult {
    let (h, source, id, disp) = park_unverified_review_submission()?;

    let retry = run_review_pass(&h, &source, &disp, 16)?;
    assert!(retry.sent_decisions.is_empty());
    assert!(
        retry
            .partial_errors
            .iter()
            .any(|err| err.message().as_str().contains("start remains unverified")),
        "{:?}",
        retry.partial_errors
    );
    assert_eq!(prompts_sent(&disp).len(), 2);
    assert_eq!(disp.commands.start_count(), 2);

    let state = h
        .store
        .load_state()?
        .ok_or("state after unverified retry")?;
    let decision = state.active_decision(&id).ok_or("unverified retry")?;
    assert_eq!(decision.status(), DecisionStatus::Pending);
    assert!(decision.has_unverified_direct_submission());
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .attempts,
        2
    );

    disp.commands.exists.set(false);
    disp.commands.has_agent.set(false);
    let parked_again = run_review_pass(&h, &source, &disp, 18)?;
    assert!(parked_again.sent_decisions.is_empty());
    assert_eq!(prompts_sent(&disp).len(), 2);
    let plan = parked_again.plan.ok_or("parked again plan")?;
    assert!(plan.items.iter().any(|item| {
        item.candidate.id == id.as_str() && item.reason == Reason::ReviewVerdictHuman
    }));

    disp.commands.start_effective.set(true);
    for minutes in [20, 22] {
        let later = run_review_pass(&h, &source, &disp, minutes)?;
        assert!(later.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 2);
        assert_eq!(disp.commands.start_count(), 2);
        let plan = later.plan.ok_or("later plan")?;
        assert!(plan.items.iter().any(|item| {
            item.candidate.id == id.as_str() && item.reason == Reason::ReviewVerdictHuman
        }));
    }

    let state = h.store.load_state()?.ok_or("final state")?;
    let decision = state.active_decision(&id).ok_or("final parked decision")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    assert_eq!(
        decision
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .map(NonEmptyText::as_str),
        Some(UNCERTAIN_SUBMISSION_REASON)
    );
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .attempts,
        2
    );
    Ok(())
}

#[test]
fn parked_unverified_submission_stays_parked_for_untracked_branch_session_or_question() -> TestResult
{
    {
        let (h, source, id, disp) = park_unverified_review_submission()?;
        let lock = h.lock()?;
        let mut state = lock.load_state()?.ok_or("state")?;
        state.planning_mut().session_cleanups.clear();
        lock.save_state(&state)?;
        lock.release()?;

        disp.commands.exists.set(true);
        disp.commands.has_agent.set(true);
        "idle".clone_into(&mut disp.commands.status.borrow_mut());
        disp.commands.start_effective.set(true);

        let pass = run_review_pass(&h, &source, &disp, 16)?;
        assert!(pass.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 1);
        let plan = pass.plan.ok_or("plan")?;
        assert!(plan.items.iter().any(|item| {
            item.candidate.id == id.as_str() && item.reason == Reason::ReviewVerdictHuman
        }));
    }

    {
        let (h, source, id, disp) = park_unverified_review_submission()?;
        let pr = source.0.pull_requests().first().ok_or("pr")?;
        let lock = h.lock()?;
        let mut state = lock.load_state()?.ok_or("state")?;
        state.set_decision_human_context(
            &id,
            agent_supervisor_store::store::HumanDecisionContext {
                work_id: NonEmptyText::parse(format!("pr:{}", pr.key()))?,
                question: Some(NonEmptyText::parse("Clarify expected behavior?")?),
                explicit: true,
            },
        )?;
        lock.save_state(&state)?;
        lock.release()?;

        disp.commands.start_effective.set(true);
        let pass = run_review_pass(&h, &source, &disp, 16)?;
        assert!(pass.sent_decisions.is_empty());
        assert_eq!(prompts_sent(&disp).len(), 1);
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state.active_decision(&id).ok_or("decision")?.status(),
            DecisionStatus::AwaitingHuman
        );
    }

    Ok(())
}
