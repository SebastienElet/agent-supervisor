use agent_supervisor_planning::Reason;

use super::*;

#[test]
fn transient_done_flicker_followed_by_working_does_not_emit_or_notify_finished_without_pr()
-> TestResult {
    let f = CompletionFixture::launched(None, true)?;
    f.mark_done(1, 3);
    f.pass_at("2026-12-15T14:04:00Z")?;

    let after_flicker = f.h.store.load_state()?.ok_or("state after flicker")?;
    assert!(
        !after_flicker
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "finished_without_pr"),
        "single done observation must not emit finished_without_pr"
    );
    assert!(
        f.sent_webhooks.borrow().is_empty(),
        "single done observation must not deliver finished_without_pr webhook"
    );
    assert!(
        after_flicker
            .planning()
            .step_results
            .get(WORK)
            .is_none_or(|results| !results.contains_key("steps.ticket.start.result")),
        "single done observation must not mark step completed"
    );

    f.mark_status("working", 4);
    f.pass_at("2026-12-15T14:06:00Z")?;

    let after_resume = f.h.store.load_state()?.ok_or("state after resume")?;
    let execution = after_resume
        .planning()
        .executions
        .get(WORK)
        .ok_or("execution")?;
    assert!(execution.completion.is_none());
    assert!(!execution.is_completion_confirmed());
    assert!(
        !after_resume
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "finished_without_pr")
    );
    assert!(f.sent_webhooks.borrow().is_empty());
    Ok(())
}

#[test]
fn agent_waiting_on_background_command_resets_confirmation_on_resume_and_new_turn() -> TestResult {
    let f = CompletionFixture::launched(None, true)?;
    f.mark_done(1, 3);
    for at in [
        "2026-12-15T14:04:00Z",
        "2026-12-15T14:06:00Z",
        "2026-12-15T14:08:00Z",
    ] {
        f.pass_at(at)?;
    }
    let waiting = f.h.store.load_state()?.ok_or("waiting state")?;
    assert!(
        !waiting
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr"),
        "240s elapsed must stay below 300s default confirmation period"
    );
    assert!(f.sent_webhooks.borrow().is_empty());

    f.mark_status("working", 4);
    f.pass_at("2026-12-15T14:09:00Z")?;

    f.mark_done(2, 5);
    f.pass_at("2026-12-15T14:11:00Z")?;

    f.mark_done(3, 7);
    f.pass_at("2026-12-15T14:17:00Z")?;
    let after_between_polls_turn = f.h.store.load_state()?.ok_or("state after new turn")?;
    assert!(
        !after_between_polls_turn
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr"),
        "advancing completion_seq between polls must restart the confirmation window"
    );
    assert!(f.sent_webhooks.borrow().is_empty());
    let execution = after_between_polls_turn
        .planning()
        .executions
        .get(WORK)
        .ok_or("execution")?;
    let completion = execution.completion.as_ref().ok_or("pending completion")?;
    assert_eq!(completion.observed_at.as_str(), "2026-12-15T14:17:00Z");
    assert_eq!(completion.completion_seq, 3);
    assert!(!completion.confirmed);
    Ok(())
}

#[test]
fn stopped_agent_without_pr_persists_incident_and_notifies_once_after_confirmation_period()
-> TestResult {
    let f = CompletionFixture::launched(Some(120), true)?;
    f.mark_done(1, 3);
    f.pass_at("2026-12-15T14:12:00Z")?;

    f.mark_status("idle", 4);
    f.pass_at("2026-12-15T14:13:00Z")?;
    let unconfirmed = f.h.store.load_state()?.ok_or("unconfirmed state")?;
    assert!(
        !unconfirmed
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(f.sent_webhooks.borrow().is_empty());

    let report = f.pass_at("2026-12-15T14:14:00Z")?;
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert!(
        plan.items
            .iter()
            .all(|item| item.candidate.work_id != WORK || item.reason != Reason::ActiveSession)
    );
    let confirmed = f.h.store.load_state()?.ok_or("confirmed state")?;
    let alerts: Vec<_> = confirmed
        .decisions()
        .iter()
        .filter(|d| d.kind().as_str() == "finished_without_pr")
        .collect();
    assert_eq!(alerts.len(), 1);
    assert_eq!(
        alerts.first().map(|d| d.status()),
        Some(DecisionStatus::Sent)
    );
    assert_eq!(*f.sent_webhooks.borrow(), vec!["finished_without_pr"]);
    assert_eq!(
        confirmed
            .planning()
            .step_results
            .get(WORK)
            .and_then(|results| results.get("steps.ticket.start.result"))
            .map(String::as_str),
        Some("completed")
    );

    f.pass_at("2026-12-15T14:16:00Z")?;
    let repeated = f.h.store.load_state()?.ok_or("repeated state")?;
    assert_eq!(
        repeated
            .decisions()
            .iter()
            .filter(|d| d.kind().as_str() == "finished_without_pr")
            .count(),
        1
    );
    assert_eq!(*f.sent_webhooks.borrow(), vec!["finished_without_pr"]);
    Ok(())
}

#[test]
fn finished_without_pr_without_question_rechecks_once_before_webhook_delivery() -> TestResult {
    let f = CompletionFixture::launched(Some(60), true)?;
    f.mark_done(1, 3);
    f.pass_at("2026-12-15T14:12:00Z")?;
    f.dispatcher
        .commands
        .snapshot_responses
        .borrow_mut()
        .extend([
            Ok(dispatch_snapshot_json("done", 3, Some(1))),
            Ok(dispatch_snapshot_json("done", 3, Some(1))),
            Err("unexpected extra Herdr read".to_owned()),
        ]);
    f.pass_at("2026-12-15T14:13:00Z")?;
    assert_eq!(*f.sent_webhooks.borrow(), vec!["finished_without_pr"]);
    assert_eq!(f.dispatcher.commands.snapshot_responses.borrow().len(), 1);
    Ok(())
}
