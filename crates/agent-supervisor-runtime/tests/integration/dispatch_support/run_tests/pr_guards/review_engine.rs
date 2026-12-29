use agent_supervisor_config::{Permission, WorkflowForge};
use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_forge::Target;
use agent_supervisor_runtime::review::{
    Progress, ReviewLockAcquisition, review_key, try_acquire_review_lock,
};

use super::*;

#[test]
fn parked_review_only_resumes_with_a_current_request_and_without_question() -> TestResult {
    for (profile, question, requested, status) in [
        (None, None, true, DecisionStatus::AwaitingHuman),
        (
            Some("codex"),
            Some("Which behavior is intended?"),
            true,
            DecisionStatus::AwaitingHuman,
        ),
        (Some("codex"), None, false, DecisionStatus::Obsolete),
    ] {
        let mut h = Harness::new(false)?;
        configure(&mut h, "", profile)?;
        let source = source(&h, Some("develop"), "contributor", None, requested)?;
        let id = park_review(&mut h, &source, question)?;
        h.save_state()?;
        let report = run_review_pass(&h, &source, &h.dispatcher()?, 12)?;
        assert!(!report.sent_decisions.contains(&id));
        let state = h.store.load_state()?.ok_or("state")?;
        let review = state.find_decision(&id).ok_or("parked review")?;
        assert_eq!(review.status(), status);
        assert_eq!(
            review
                .human_context()
                .and_then(|context| context.question.as_ref())
                .map(NonEmptyText::as_str),
            question
        );
    }
    Ok(())
}

#[test]
fn configured_review_engine_keeps_parked_requests_out_of_direct_dispatch() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_detached_review_engine(&mut h)?;
    let source = source(&h, Some("develop"), "contributor", None, true)?;
    let id = park_review(&mut h, &source, None)?;
    h.save_state()?;
    let report = run_review_pass(&h, &source, &h.dispatcher()?, 12)?;
    assert!(!report.sent_decisions.contains(&id));
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.active_decision(&id).ok_or("parked review")?.status(),
        DecisionStatus::AwaitingHuman
    );
    Ok(())
}

#[test]
fn configured_review_engine_spawns_detached_worker_with_idempotency_guard() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_detached_review_engine(&mut h)?;
    let source = source(&h, Some("develop"), "contributor", None, true)?;
    h.save_state()?;

    let disp = h.dispatcher()?;
    let first = run_review_pass(&h, &source, &disp, 12)?;
    assert!(first.sent_decisions.is_empty());
    let detached = disp.commands.detached_calls.borrow().clone();
    assert_eq!(detached.len(), 1, "expected one detached review spawn");
    let (_, args) = detached.first().ok_or("detached args")?;
    assert_eq!(args.first().map(String::as_str), Some("review"));
    assert!(args.windows(2).any(|pair| pair == ["--repo", REPO]));
    assert!(args.windows(2).any(|pair| pair == ["--pr", "7"]));
    assert!(args.windows(2).any(|pair| pair == ["--context", "work"]));
    assert!(args.windows(2).any(|pair| pair == ["--bot", "work-bot"]));

    let target = Target {
        context: "work".to_owned(),
        forge: WorkflowForge::Github,
        repository: REPO.to_owned(),
        number: 7,
        bot: "work-bot".to_owned(),
    };
    let ReviewLockAcquisition::Acquired(review_lock) =
        try_acquire_review_lock(h.store.paths(), &target)?
    else {
        return Err("expected to acquire review lock for idempotency test".into());
    };
    let second_disp = h.dispatcher()?;
    let second = run_review_pass(&h, &source, &second_disp, 14)?;
    review_lock.release()?;
    assert!(second.sent_decisions.is_empty());
    assert!(
        second_disp.commands.detached_calls.borrow().is_empty(),
        "idempotency guard must prevent duplicate review spawns while review lock is held"
    );

    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    state.planning_mut().reviews.insert(
        review_key(&target),
        Progress {
            started: true,
            evaluation: None,
            completed: vec![Permission::Publish, Permission::Approve, Permission::Merge],
            intent: None,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;

    let third_disp = h.dispatcher()?;
    let third = run_review_pass(&h, &source, &third_disp, 16)?;
    assert_eq!(third.sent_decisions.len(), 1);
    assert!(
        third_disp.commands.detached_calls.borrow().is_empty(),
        "already merged review must mark decision sent without spawning a worker"
    );
    Ok(())
}
