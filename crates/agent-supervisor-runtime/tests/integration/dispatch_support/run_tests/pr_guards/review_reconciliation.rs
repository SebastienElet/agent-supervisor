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
