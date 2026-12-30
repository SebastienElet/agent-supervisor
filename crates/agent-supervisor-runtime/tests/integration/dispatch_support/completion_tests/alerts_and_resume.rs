use super::*;

#[test]
fn unfinished_incident_reopens_on_later_stop_without_repeating_the_question() -> TestResult {
    let f = CompletionFixture::launched(Some(60), true)?;
    save_origin_question(
        &f.h.store,
        WORK,
        "Which validation environment should I use?",
    )?;

    f.mark_done(1, 3);
    f.pass_at("2026-12-15T14:12:00Z")?;
    let pane = PaneOutput {
        commands: &f.dispatcher.commands,
        output: Some("• A different question from the terminal?"),
        reads: Cell::new(0),
    };
    f.pass_with_pane(&pane, "2026-12-15T14:13:00Z")?;
    assert_eq!(pane.reads.get(), 0);

    let sent_state = f.h.store.load_state()?.ok_or("sent state")?;
    let sent_alert = sent_state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "finished_without_pr")
        .ok_or("sent finished_without_pr")?
        .clone();
    let context = sent_alert.human_context().ok_or("human context")?;
    assert_eq!(context.work_id.as_str(), WORK);
    assert_eq!(
        context.question.as_ref().map(NonEmptyText::as_str),
        Some("Which validation environment should I use?")
    );
    assert_eq!(sent_alert.status(), DecisionStatus::Pending);
    assert_eq!(*f.sent_webhooks.borrow(), vec!["agent_question"]);

    f.mark_status("working", 4);
    f.pass_at("2026-12-15T14:14:00Z")?;
    let after_sent_resume = f.h.store.load_state()?.ok_or("after sent resume")?;
    assert!(
        !after_sent_resume
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(
        after_sent_resume
            .historical_decision(sent_alert.id())
            .is_some_and(|d| d.status() == DecisionStatus::Obsolete)
    );

    f.mark_done(2, 5);
    f.pass_at("2026-12-15T14:25:00Z")?;
    f.pass_at("2026-12-15T14:26:00Z")?;
    let final_state = f.h.store.load_state()?.ok_or("final state")?;
    let second_alert = final_state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "finished_without_pr")
        .ok_or("second finished_without_pr")?;
    assert!(
        second_alert
            .human_context()
            .ok_or("second human context")?
            .question
            .is_none()
    );
    assert!(
        final_state
            .decisions()
            .iter()
            .all(|d| d.kind().as_str() != "agent_question")
    );
    assert_ne!(second_alert.id(), sent_alert.id());
    assert_eq!(
        *f.sent_webhooks.borrow(),
        vec!["agent_question", "finished_without_pr"]
    );
    Ok(())
}
