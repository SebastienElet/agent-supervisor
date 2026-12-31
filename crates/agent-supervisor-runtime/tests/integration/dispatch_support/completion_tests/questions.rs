use agent_supervisor_domain::AdapterResult;
use agent_supervisor_runtime::run::{
    DegradedScopes, ReevaluationOutcome, evaluate_pending_decision_with_herdr,
};
use agent_supervisor_store::store::{DecisionRecord, HumanDecisionContext};

use super::*;

fn adapter_with_dependency(
    initial: &AdapterResult,
    resolution: &str,
) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut raw = serde_json::to_value(initial)?;
    *raw.pointer_mut("/tickets/0/scheduling/dependencies")
        .ok_or("dependencies")? = json!([
        {"key": "acme-corp/service#2", "resolution": resolution, "forge_lookup": false}
    ]);
    Ok(serde_json::from_value(raw)?)
}

#[test]
fn a_question_on_a_handled_launch_creates_one_operator_notification() -> TestResult {
    let f = CompletionFixture::launched(None, true)?;
    let lock = f.h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let origin = DecisionId::parse(
        &state
            .planning()
            .executions
            .get(WORK)
            .ok_or("execution")?
            .decision_id,
    )?;
    state.mark_direct_decision_completed(
        &origin,
        Timestamp::parse("2026-12-15T14:03:00Z")?,
        NonEmptyText::parse("Step completed")?,
    )?;
    state.record_agent_question(&origin, NonEmptyText::parse("Which target should I use?")?)?;
    lock.save_state(&state)?;
    lock.release()?;

    f.dispatcher.commands.completion.set(Some(1));
    f.mark_status("idle", 3);
    f.pass_at("2026-12-15T14:14:00Z")?;
    f.pass_at("2026-12-15T14:16:00Z")?;
    assert_eq!(*f.sent_webhooks.borrow(), vec!["agent_question"]);
    let state = f.h.store.load_state()?.ok_or("state")?;
    let question = state
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "agent_question")
        .and_then(DecisionRecord::human_context)
        .ok_or("operator question")?;
    assert_eq!(
        question.question.as_ref().map(NonEmptyText::as_str),
        Some("Which target should I use?")
    );
    Ok(())
}

#[test]
fn closing_a_session_with_an_unanswered_question_does_not_restart_the_ticket() -> TestResult {
    let f = CompletionFixture::launched(None, true)?;
    save_origin_question(
        &f.h.store,
        WORK,
        "The options use different inputs. Which input should I use?",
    )?;
    f.mark_done(1, 3);
    f.pass_at("2026-12-15T14:15:00Z")?;
    assert_eq!(*f.sent_webhooks.borrow(), vec!["agent_question"]);

    f.dispatcher.commands.exists.set(false);
    for at in ["2026-12-15T14:27:00Z", "2026-12-15T14:45:00Z"] {
        assert!(f.pass_at(at)?.sent_decisions.is_empty());
    }
    assert_eq!(*f.sent_webhooks.borrow(), vec!["agent_question"]);
    assert_eq!(f.dispatcher.commands.prompt_count(), 1);
    Ok(())
}

#[test]
fn a_question_recorded_on_the_completion_alert_survives_loss_of_the_agent() -> TestResult {
    let f = CompletionFixture::launched(Some(120), false)?;
    f.mark_done(1, 3);
    for at in ["2026-12-15T14:12:00Z", "2026-12-15T14:15:00Z"] {
        f.pass_at(at)?;
    }
    let lock = f.h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let alert = state
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "finished_without_pr")
        .ok_or("completion alert")?
        .id()
        .clone();
    state.set_decision_human_context(
        &alert,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(WORK)?,
            question: Some(NonEmptyText::parse("Can you validate the result?")?),
            explicit: true,
        },
    )?;
    lock.save_state(&state)?;
    lock.release()?;
    f.dispatcher.commands.exists.set(false);

    for at in ["2026-12-15T14:25:00Z", "2026-12-15T14:35:00Z"] {
        let report = f.pass_at(at)?;
        assert!(
            report.sent_decisions.is_empty(),
            "{:?}",
            report.sent_decisions
        );
        assert!(
            f.h.store
                .load_state()?
                .ok_or("state")?
                .active_decision(&alert)
                .is_some()
        );
    }
    Ok(())
}

#[test]
fn prerequisite_wait_question_on_blocked_ticket_auto_resolves_and_resumes_when_unblocked()
-> TestResult {
    let f = CompletionFixture::launched(None, true)?;
    let initial = f.source.0.borrow().clone();
    f.source.set(adapter_with_dependency(&initial, "open")?);
    save_origin_question(
        &f.h.store,
        WORK,
        "Prerequisite acme-corp/service#2 is still Todo; should I wait for #2 or deliver it in the same PR?",
    )?;

    f.mark_done(1, 3);
    f.dispatcher.commands.pane_output.set(Some(
        "• Prerequisite acme-corp/service#2 is not on main yet. Should I wait for #2 or deliver it in the same PR?",
    ));

    let blocked_pass = f.pass_at("2026-12-15T14:15:00Z")?;
    assert!(
        f.sent_webhooks.borrow().is_empty(),
        "{:?}",
        f.sent_webhooks.borrow()
    );
    assert!(blocked_pass.sent_decisions.is_empty());
    let plan = blocked_pass.plan.ok_or("plan")?;
    let item = plan
        .items
        .iter()
        .find(|item| item.candidate.work_id == WORK)
        .ok_or("planned item")?;
    assert_eq!(item.reason.as_str(), "WAIT_DEPENDENCY");
    assert!(item.explanation.contains("acme-corp/service#2"));

    let confirmed = f.pass_at("2026-12-15T14:26:00Z")?;
    assert!(
        f.sent_webhooks.borrow().is_empty(),
        "{:?}",
        f.sent_webhooks.borrow()
    );
    assert!(confirmed.sent_decisions.is_empty());
    let persisted = f.h.store.load_state()?.ok_or("persisted state")?;
    assert!(
        persisted
            .decisions()
            .iter()
            .all(|d| !matches!(d.kind().as_str(), "agent_question" | "finished_without_pr")),
        "unexpected alerts: {:?}",
        persisted.decisions()
    );

    f.source
        .set(adapter_with_dependency(&initial, "completed")?);
    let unblocked = f.pass_at("2026-12-15T14:30:00Z")?;
    assert!(
        f.sent_webhooks.borrow().is_empty(),
        "{:?}",
        f.sent_webhooks.borrow()
    );
    assert_eq!(unblocked.sent_decisions.len(), 1);
    assert_eq!(f.dispatcher.commands.prompt_count(), 2);
    Ok(())
}

#[test]
fn unrelated_question_on_blocked_ticket_is_still_sent_to_the_operator() -> TestResult {
    let f = CompletionFixture::launched(None, true)?;
    let initial = f.source.0.borrow().clone();
    f.source.set(adapter_with_dependency(&initial, "open")?);
    save_origin_question(
        &f.h.store,
        WORK,
        "Should we drop the legacy v1 endpoint or keep it deprecated?",
    )?;
    f.mark_done(1, 3);
    f.pass_at("2026-12-15T14:15:00Z")?;
    assert_eq!(*f.sent_webhooks.borrow(), vec!["agent_question"]);
    Ok(())
}

#[test]
fn mixed_dependency_wait_and_operator_decision_preserves_question_across_unblock() -> TestResult {
    let cases = [
        "Autorisez-vous l’accès des prestataires aux exports déjà disponibles ?",
        "La dépendance est en attente. Autorisez-vous l’accès des prestataires aux exports déjà disponibles ?",
        "While we wait for #2, should we drop the legacy v1 endpoint or keep it deprecated?",
        "Should I wait for #2? Please approve guest access.",
    ];
    for question in cases {
        let f = CompletionFixture::launched(None, true)?;
        let initial = f.source.0.borrow().clone();
        f.source.set(adapter_with_dependency(&initial, "open")?);
        save_origin_question(&f.h.store, WORK, question)?;
        f.mark_done(1, 3);

        let first = f.pass_at("2026-12-15T14:15:00Z")?;
        assert_eq!(
            *f.sent_webhooks.borrow(),
            vec!["agent_question"],
            "first pass notifications for: {question}"
        );
        let first_plan = first.plan.ok_or("first plan")?;
        let first_item = first_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == WORK)
            .ok_or("first planned item")?;
        assert_eq!(first_item.reason.as_str(), "WAIT_DEPENDENCY", "{question}");

        let second = f.pass_at("2026-12-15T14:26:00Z")?;
        assert_eq!(
            *f.sent_webhooks.borrow(),
            vec!["agent_question"],
            "repeated pass must not duplicate notification for: {question}"
        );
        assert!(second.sent_decisions.is_empty(), "{question}");
        let second_plan = second.plan.ok_or("second plan")?;
        let second_item = second_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == WORK)
            .ok_or("second planned item")?;
        assert_eq!(second_item.reason.as_str(), "WAIT_DEPENDENCY", "{question}");

        f.source
            .set(adapter_with_dependency(&initial, "completed")?);
        let unblocked = f.pass_at("2026-12-15T14:30:00Z")?;
        assert_eq!(
            *f.sent_webhooks.borrow(),
            vec!["agent_question"],
            "unblocked pass must not duplicate notification for: {question}"
        );
        assert!(
            unblocked.sent_decisions.is_empty(),
            "unblocked pass must not relaunch with unanswered question for: {question}"
        );
        assert_eq!(
            f.dispatcher.commands.prompt_count(),
            1,
            "prompt count must stay 1 for: {question}"
        );
        let unblocked_plan = unblocked.plan.ok_or("unblocked plan")?;
        let unblocked_item = unblocked_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == WORK)
            .ok_or("unblocked planned item")?;
        assert_eq!(unblocked_item.reason.as_str(), "HANDLED", "{question}");

        let persisted = f.h.store.load_state()?.ok_or("persisted state")?;
        let preserved = persisted
            .decisions()
            .iter()
            .find(|decision| decision.kind().as_str() == "agent_question")
            .and_then(DecisionRecord::human_context)
            .ok_or("preserved operator question")?;
        assert_eq!(preserved.work_id.as_str(), WORK, "{question}");
        assert_eq!(
            preserved.question.as_ref().map(NonEmptyText::as_str),
            Some(question),
            "{question}"
        );

        f.mark_status("working", 4);
        assert!(f.pass_at("2026-12-15T14:35:00Z")?.sent_decisions.is_empty());
        f.mark_done(2, 5);
        assert!(f.pass_at("2026-12-15T14:40:00Z")?.sent_decisions.is_empty());
        let after_answer = f.h.store.load_state()?.ok_or("after answer state")?;
        assert!(
            after_answer
                .decisions()
                .iter()
                .all(|decision| decision.kind().as_str() != "agent_question"),
            "later agent completion must retire answered question for: {question}"
        );
    }
    Ok(())
}

#[test]
fn closed_session_after_unblock_still_preserves_unanswered_mixed_question() -> TestResult {
    let question = "La dépendance est en attente. Autorisez-vous l’accès des prestataires aux exports déjà disponibles ?";
    let f = CompletionFixture::launched(None, true)?;
    let initial = f.source.0.borrow().clone();
    f.source.set(adapter_with_dependency(&initial, "open")?);
    save_origin_question(&f.h.store, WORK, question)?;
    f.mark_done(1, 3);

    f.pass_at("2026-12-15T14:15:00Z")?;
    f.pass_at("2026-12-15T14:26:00Z")?;
    f.dispatcher.commands.exists.set(false);
    f.source
        .set(adapter_with_dependency(&initial, "completed")?);

    let unblocked = f.pass_at("2026-12-15T14:30:00Z")?;
    assert!(unblocked.sent_decisions.is_empty());
    assert_eq!(*f.sent_webhooks.borrow(), vec!["agent_question"]);
    assert_eq!(f.dispatcher.commands.prompt_count(), 1);
    let persisted = f.h.store.load_state()?.ok_or("persisted state")?;
    let preserved = persisted
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "agent_question")
        .and_then(DecisionRecord::human_context)
        .ok_or("preserved operator question")?;
    assert_eq!(preserved.work_id.as_str(), WORK);
    assert_eq!(
        preserved.question.as_ref().map(NonEmptyText::as_str),
        Some(question)
    );
    Ok(())
}

#[test]
fn terminal_inference_backfills_mixed_question_on_unmanaged_blocked_session() -> TestResult {
    for (pane_text, expected_question) in [
        (
            "• La dépendance est en attente. Autorisez-vous l’accès des prestataires aux exports déjà disponibles ?",
            Some(
                "La dépendance est en attente. Autorisez-vous l’accès des prestataires aux exports déjà disponibles ?",
            ),
        ),
        (
            "• While we wait for #2, should we drop the legacy v1 endpoint or keep it deprecated?",
            Some(
                "While we wait for #2, should we drop the legacy v1 endpoint or keep it deprecated?",
            ),
        ),
        (
            "• Prerequisite acme-corp/service#2 is not on main yet. Should I wait for #2 or deliver it in the same PR?",
            None,
        ),
    ] {
        let f = CompletionFixture::new(None, true)?;
        let initial = f.source.0.borrow().clone();
        f.source.set(adapter_with_dependency(&initial, "open")?);
        f.pass_at("2026-12-15T14:00:00Z")?;

        f.mark_status("blocked", 3);
        let pane = PaneOutput {
            commands: &f.dispatcher.commands,
            output: Some(pane_text),
            reads: Cell::new(0),
        };
        f.pass_with_pane(&pane, "2026-12-15T14:15:00Z")?;
        assert!(pane.reads.get() >= 1, "{pane_text}");
        let persisted = f.h.store.load_state()?.ok_or("persisted state")?;
        let decision = persisted
            .decisions()
            .iter()
            .find(|decision| decision.kind().as_str() == "declared_blocked")
            .ok_or("active declared_blocked")?;
        let ctx = decision.human_context().ok_or("human context")?;
        assert_eq!(ctx.work_id.as_str(), WORK, "{pane_text}");
        assert_eq!(
            ctx.question.as_ref().map(NonEmptyText::as_str),
            expected_question,
            "{pane_text}"
        );
        if expected_question.is_some() {
            assert_eq!(
                *f.sent_webhooks.borrow(),
                vec!["declared_blocked"],
                "{pane_text}"
            );
        } else {
            assert!(
                f.sent_webhooks.borrow().is_empty(),
                "pure wait must not notify: {pane_text}"
            );
        }
    }
    Ok(())
}

#[test]
fn unfinished_ticket_resumes_after_closed_sessions_with_a_persisted_start_limit() -> TestResult {
    let f = CompletionFixture::new(None, true)?;
    f.pass_at("2026-12-15T14:00:00Z")?;
    for (at, expected_starts) in [
        ("2026-12-15T14:02:00Z", 1),
        ("2026-12-15T14:04:00Z", 1),
        ("2026-12-15T14:06:00Z", 1),
        ("2026-12-15T14:08:00Z", 0),
    ] {
        assert_eq!(f.pass_at(at)?.sent_decisions.len(), expected_starts, "{at}");
        f.dispatcher.commands.exists.set(false);
        "idle".clone_into(&mut f.dispatcher.commands.status.borrow_mut());
    }
    let final_pass = f.pass_at("2026-12-15T14:45:00Z")?;
    assert!(final_pass.sent_decisions.is_empty());
    assert!(f.sent_webhooks.borrow().is_empty());
    assert_eq!(f.dispatcher.commands.prompt_count(), 3);
    Ok(())
}

#[test]
fn pending_finished_without_pr_becomes_obsolete_on_working_resume_without_pr() -> TestResult {
    let f = CompletionFixture::launched(Some(60), false)?;
    let initial = f.source.0.borrow().clone();
    f.mark_done(1, 3);
    f.pass_at("2026-12-15T14:12:00Z")?;
    f.pass_at("2026-12-15T14:13:00Z")?;

    let mut pending_state = f.h.store.load_state()?.ok_or("pending state")?;
    pending_state.set_live_adapters(std::slice::from_ref(&initial));
    let pending_alert = pending_state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "finished_without_pr")
        .ok_or("pending finished_without_pr")?
        .clone();
    assert_eq!(pending_alert.status(), DecisionStatus::Pending);

    f.mark_status("working", 4);
    let working_herdr = HerdrSource::read_snapshot(&f.dispatcher.commands)?;
    assert!(matches!(
        evaluate_pending_decision_with_herdr(
            &pending_alert,
            AdapterId::Github,
            &DegradedScopes::from_adapter_result(&initial),
            &pending_state,
            &working_herdr,
        ),
        ReevaluationOutcome::Obsolete { .. }
    ));

    f.pass_at("2026-12-15T14:14:00Z")?;
    let after_pending_resume = f.h.store.load_state()?.ok_or("after pending resume")?;
    assert!(
        !after_pending_resume
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(
        after_pending_resume
            .historical_decision(pending_alert.id())
            .is_some_and(|d| d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}
