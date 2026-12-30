use agent_supervisor_store::store::{DecisionRecord, DeliveryChannel};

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
            .is_some()
    );
    assert_ne!(second_alert.id(), sent_alert.id());
    assert_eq!(f.sent_webhooks.borrow().len(), 1);
    Ok(())
}

fn assert_missing_output_is_harmless(f: &CompletionFixture, before: &DecisionRecord) -> TestResult {
    let unavailable = PaneOutput {
        commands: &f.dispatcher.commands,
        output: None,
        reads: Cell::new(0),
    };
    let report = f.pass_with_pane(&unavailable, "2026-12-15T14:14:00Z")?;
    assert!(report.sent_decisions.is_empty());
    assert!(unavailable.reads.get() > 0);
    let persisted = f.h.store.load_state()?.ok_or("state after read failure")?;
    assert_eq!(persisted.active_decision(before.id()), Some(before));
    Ok(())
}

#[test]
fn existing_completion_alerts_get_a_question_without_changing_status_or_resending() -> TestResult {
    for expected in [
        DecisionStatus::Pending,
        DecisionStatus::Sent,
        DecisionStatus::AwaitingHuman,
    ] {
        let f = CompletionFixture::launched(Some(60), true)?;
        let silent = WorkflowDispatcher {
            config: f.dispatcher.config.clone(),
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        silent.commands.completion.set(Some(1));
        silent.commands.seq.set(3);
        "done".clone_into(&mut silent.commands.status.borrow_mut());
        f.mark_done(1, 3);
        run_pass_at(
            &f.h,
            Timestamp::parse("2026-12-15T14:12:00Z")?,
            &silent.commands,
            &[&f.source],
            &silent,
        )?;
        run_pass_at(
            &f.h,
            Timestamp::parse("2026-12-15T14:13:00Z")?,
            &silent.commands,
            &[&f.source],
            &silent,
        )?;

        let lock = f.h.lock()?;
        let mut state = lock.load_state()?.ok_or("state")?;
        let id = state
            .decisions()
            .iter()
            .find(|decision| decision.kind().as_str() == "finished_without_pr")
            .ok_or("completion alert")?
            .id()
            .clone();
        if expected != DecisionStatus::Pending {
            let at = Timestamp::parse("2026-12-15T14:13:00Z")?;
            state.mark_decision_sent_via(&id, at.clone(), DeliveryChannel::Webhook)?;
            if expected == DecisionStatus::AwaitingHuman {
                state.await_decision_human(
                    &id,
                    at,
                    NonEmptyText::parse("Awaiting the operator")?,
                )?;
            }
            lock.save_state(&state)?;
        }
        let before = state.active_decision(&id).ok_or("original alert")?;
        assert_eq!(before.status(), expected);
        assert!(
            before
                .human_context()
                .ok_or("original context")?
                .question
                .is_none()
        );
        lock.release()?;

        if expected != DecisionStatus::Pending {
            assert_missing_output_is_harmless(&f, before)?;
        }

        let pane = PaneOutput {
            commands: &f.dispatcher.commands,
            output: Some(
                "› User prompt\n• An earlier turn.\n• Which target should I use?\n──\n› Suggested prompt",
            ),
            reads: Cell::new(0),
        };
        let report = f.pass_with_pane(&pane, "2026-12-15T14:15:00Z")?;
        assert_eq!(
            report.sent_decisions.len(),
            usize::from(expected == DecisionStatus::Pending)
        );
        assert_eq!(pane.reads.get(), 1);
        let persisted = f.h.store.load_state()?.ok_or("state after backfill")?;
        let enriched = persisted.active_decision(&id).ok_or("enriched alert")?;
        assert_eq!(enriched.status(), before.status());
        assert_eq!(enriched.transitions(), before.transitions());
        assert_eq!(enriched.updated_at(), before.updated_at());
        let context = enriched.human_context().ok_or("enriched context")?;
        assert_eq!(context.work_id.as_str(), WORK);
        assert_eq!(
            context.question.as_ref().map(NonEmptyText::as_str),
            Some("Which target should I use?")
        );
        assert_eq!(
            f.sent_webhooks.borrow().len(),
            usize::from(expected == DecisionStatus::Pending)
        );

        let report = f.pass_with_pane(&pane, "2026-12-15T14:16:00Z")?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(pane.reads.get(), 1);
    }
    Ok(())
}
