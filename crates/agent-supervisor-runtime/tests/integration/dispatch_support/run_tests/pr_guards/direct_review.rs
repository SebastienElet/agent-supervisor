use agent_supervisor_planning::{CandidateKind, Reason};
use agent_supervisor_store::store::DeliveryChannel;
use serde_json::json;

use super::*;

#[test]
fn parked_review_uses_configured_profile_and_priority_then_archives_the_head() -> TestResult {
    for profile in ["codex", "claude"] {
        let mut h = Harness::new(false)?;
        configure(&mut h, "", Some(profile))?;
        let requested_source = source(&h, Some("develop"), "contributor", None, true)?;
        let id = park_review(&mut h, &requested_source, None)?;
        h.save_state()?;
        let dispatcher = h.dispatcher()?;
        dispatcher.commands.has_agent.set(false);
        let report = run_review_pass(&h, &requested_source, &dispatcher, 12)?;
        assert_eq!(report.sent_decisions, std::slice::from_ref(&id));
        let plan = report.plan.ok_or("plan")?;
        assert_eq!(
            plan.selected()
                .next()
                .and_then(|candidate| candidate.step_score),
            Some(100)
        );
        assert!(plan.items.iter().any(|item| {
            item.candidate.kind == CandidateKind::Issue && item.reason == Reason::ActiveCapacity
        }));
        assert!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.windows(2).any(|words| words == ["--kind", profile]))
        );
        let state = h.store.load_state()?.ok_or("state")?;
        let decision = state.active_decision(&id).ok_or("review")?;
        assert_eq!(decision.delivery_channel(), Some(DeliveryChannel::Direct));
        assert!(decision.webhook_route().is_none());

        finish_session(&dispatcher, 1);
        run_review_pass(&h, &requested_source, &dispatcher, 14)?;
        publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:13:00Z");
        let source_without_request = source(&h, Some("develop"), "contributor", None, false)?;
        run_review_pass(&h, &source_without_request, &dispatcher, 20)?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state.find_decision(&id).ok_or("review history")?.status(),
            DecisionStatus::Handled
        );
        let report = run_review_pass(&h, &requested_source, &dispatcher, 22)?;
        assert!(
            !report
                .plan
                .ok_or("planned again")?
                .items
                .iter()
                .any(|item| item.candidate.kind == CandidateKind::Review)
        );
        assert_eq!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .filter(|(_, args)| {
                    args.get(1).is_some_and(|arg| arg == "prompt")
                        && args.iter().any(|arg| arg.contains("Review head"))
                })
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn direct_review_without_published_verdict_is_not_completed() -> TestResult {
    let mut h = Harness::new(false)?;
    configure(&mut h, "", Some("codex"))?;
    let source = source(&h, Some("develop"), "contributor", None, true)?;
    let id = park_review(&mut h, &source, None)?;
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&id)
    );

    finish_session(&dispatcher, 1);
    let stopped = run_review_pass(&h, &source, &dispatcher, 14)?;
    assert_eq!(stopped.plan.ok_or("plan")?.capacity.active.used, 1);
    *dispatcher.commands.review_lookup.borrow_mut() = Err("fixture forge unavailable".into());
    let confirmed = run_review_pass(&h, &source, &dispatcher, 20)?;
    assert!(confirmed.sent_decisions.is_empty());
    assert_eq!(confirmed.plan.ok_or("plan")?.capacity.active.used, 0);
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .active_decision(&id)
            .ok_or("unresolved review")?
            .status(),
        DecisionStatus::Sent
    );
    assert!(
        state
            .planning()
            .step_results
            .values()
            .all(|results| !results.contains_key("steps.ticket.review.result"))
    );

    *dispatcher.commands.review_lookup.borrow_mut() = Ok(json!([[]]));
    assert_eq!(
        run_review_pass(&h, &source, &dispatcher, 22)?.sent_decisions,
        std::slice::from_ref(&id)
    );
    finish_session(&dispatcher, 2);
    run_review_pass(&h, &source, &dispatcher, 24)?;
    let report = run_review_pass(&h, &source, &dispatcher, 30)?;
    assert!(report.sent_decisions.is_empty());
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert!(plan.items.iter().any(|item| {
        item.candidate.id == id.as_str() && item.reason == Reason::ReviewVerdictHuman
    }));
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.active_decision(&id).ok_or("review")?.status(),
        DecisionStatus::AwaitingHuman
    );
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
    assert!(
        run_review_pass(&h, &source, &dispatcher, 32)?
            .sent_decisions
            .is_empty()
    );

    publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:13:00Z");
    assert!(
        run_review_pass(&h, &source, &dispatcher, 34)?
            .sent_decisions
            .is_empty()
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.find_decision(&id).ok_or("published review")?.status(),
        DecisionStatus::Handled
    );
    Ok(())
}
