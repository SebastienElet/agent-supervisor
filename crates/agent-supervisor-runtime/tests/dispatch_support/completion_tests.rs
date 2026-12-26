use std::{cell::RefCell, num::NonZeroU32, rc::Rc};

use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, NonEmptyText, Timestamp};
use agent_supervisor_runtime::run::{
    AdapterSource, DegradedScopes, DisabledWakeupDispatcher, ReevaluationOutcome, RunError,
    RunPolicies, WakeupBatch, WakeupDispatcher, WakeupOutcome, dispatch::WorkflowDispatcher,
    evaluate_pending_decision_with_herdr, run_pass_with_planning,
};
use agent_supervisor_store::{
    incidents::Evidence,
    store::{DecisionId, DecisionStatus},
};
use serde_json::json;

use super::{Commands, Harness, Quota, TestResult, WORK};

struct StaticSource(RefCell<AdapterResult>);

impl AdapterSource for StaticSource {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(&self, _: Option<&ApiConsumption>, _: Timestamp) -> Result<AdapterResult, RunError> {
        Ok(self.0.borrow().clone())
    }
}

struct SpyNotifications(Rc<RefCell<Vec<String>>>);

impl WakeupDispatcher for SpyNotifications {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        for decision in &batch.decisions {
            self.0
                .borrow_mut()
                .push(decision.kind().as_str().to_owned());
        }
        Ok(WakeupOutcome::Sent)
    }
}

fn pass_at(
    h: &Harness,
    source: &StaticSource,
    dispatcher: &WorkflowDispatcher<Commands>,
    timestamp: &str,
) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
    run_pass_with_planning(
        &h.store,
        Timestamp::parse(timestamp).map_err(RunError::Validation)?,
        &dispatcher.commands,
        &[source],
        &Quota,
        dispatcher,
        &RunPolicies {
            planning: h.policy.clone(),
            ..RunPolicies::default()
        },
    )
}

fn dispatch_snapshot_json(
    status: &str,
    seq: u64,
    completion_seq: Option<u64>,
) -> serde_json::Value {
    json!({
        "result": {
            "snapshot": {
                "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": "/tmp/acme-corp/service"}}],
                "panes": [{"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"}],
                "agents": [{
                    "terminal_id": "term-1",
                    "pane_id": "pane-1",
                    "agent": "codex",
                    "agent_status": status,
                    "state_change_seq": seq,
                    "completion_seq": completion_seq
                }]
            }
        }
    })
}

#[test]
fn transient_done_flicker_followed_by_working_does_not_emit_or_notify_finished_without_pr()
-> TestResult {
    let h = Harness::new(false)?;
    let source = StaticSource(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let sent_webhooks = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent_webhooks))),
    };

    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    assert_eq!(
        pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?
            .sent_decisions
            .len(),
        1
    );

    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:04:00Z")?;

    let after_flicker = h.store.load_state()?.ok_or("state after flicker")?;
    assert!(
        !after_flicker
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "finished_without_pr"),
        "single done observation must not emit finished_without_pr"
    );
    assert!(
        sent_webhooks.borrow().is_empty(),
        "single done observation must not deliver finished_without_pr webhook"
    );
    assert!(
        after_flicker.planning().incidents.active.is_empty(),
        "single done observation must not open missing_pull_request incident"
    );
    assert!(
        after_flicker
            .planning()
            .step_results
            .get(WORK)
            .is_none_or(|results| !results.contains_key("steps.ticket.start.result")),
        "single done observation must not mark step completed"
    );

    dispatcher.commands.seq.set(4);
    "working".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:06:00Z")?;

    let after_resume = h.store.load_state()?.ok_or("state after resume")?;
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
    assert!(sent_webhooks.borrow().is_empty());
    assert!(after_resume.planning().incidents.active.is_empty());
    Ok(())
}

#[test]
fn agent_waiting_on_background_command_resets_confirmation_on_resume_and_new_turn() -> TestResult {
    let h = Harness::new(false)?;
    let source = StaticSource(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let sent_webhooks = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent_webhooks))),
    };

    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    assert_eq!(
        pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?
            .sent_decisions
            .len(),
        1
    );

    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:04:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:06:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:08:00Z")?;
    let waiting = h.store.load_state()?.ok_or("waiting state")?;
    assert!(
        !waiting
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr"),
        "240s elapsed must stay below 300s default confirmation period"
    );
    assert!(waiting.planning().incidents.active.is_empty());
    assert!(sent_webhooks.borrow().is_empty());

    dispatcher.commands.seq.set(4);
    "working".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:09:00Z")?;

    dispatcher.commands.completion.set(Some(2));
    dispatcher.commands.seq.set(5);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:11:00Z")?;

    dispatcher.commands.completion.set(Some(3));
    dispatcher.commands.seq.set(7);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:17:00Z")?;
    let after_between_polls_turn = h.store.load_state()?.ok_or("state after new turn")?;
    assert!(
        !after_between_polls_turn
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr"),
        "advancing completion_seq between polls must restart the confirmation window"
    );
    assert!(sent_webhooks.borrow().is_empty());
    assert!(
        after_between_polls_turn
            .planning()
            .incidents
            .active
            .is_empty()
    );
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
fn genuinely_stopped_agent_without_pr_escalates_once_after_configured_confirmation_period()
-> TestResult {
    let h = Harness::new(false)?;
    let source = StaticSource(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let sent_webhooks = Rc::new(RefCell::new(Vec::new()));
    let mut config = h.config()?;
    config.completion_confirm_secs = NonZeroU32::new(120).ok_or("nonzero")?;
    let dispatcher = WorkflowDispatcher {
        config,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent_webhooks))),
    };

    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    assert_eq!(
        pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?
            .sent_decisions
            .len(),
        1
    );

    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:12:00Z")?;

    dispatcher.commands.seq.set(4);
    "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:13:00Z")?;
    let unconfirmed = h.store.load_state()?.ok_or("unconfirmed state")?;
    assert!(
        !unconfirmed
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(unconfirmed.planning().incidents.active.is_empty());
    assert!(sent_webhooks.borrow().is_empty());

    pass_at(&h, &source, &dispatcher, "2026-12-15T14:14:00Z")?;
    let confirmed = h.store.load_state()?.ok_or("confirmed state")?;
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
    assert_eq!(*sent_webhooks.borrow(), vec!["finished_without_pr"]);
    assert_eq!(confirmed.planning().incidents.active.len(), 1);
    let incident_id = confirmed
        .planning()
        .incidents
        .active
        .get(WORK)
        .ok_or("missing_pull_request incident")?;
    assert_eq!(
        confirmed
            .planning()
            .incidents
            .incidents
            .get(incident_id)
            .map(|incident| incident.evidence),
        Some(Evidence::MissingPullRequest)
    );
    assert_eq!(
        confirmed
            .planning()
            .step_results
            .get(WORK)
            .and_then(|results| results.get("steps.ticket.start.result"))
            .map(String::as_str),
        Some("completed")
    );

    pass_at(&h, &source, &dispatcher, "2026-12-15T14:16:00Z")?;
    let repeated = h.store.load_state()?.ok_or("repeated state")?;
    assert_eq!(
        repeated
            .decisions()
            .iter()
            .filter(|d| d.kind().as_str() == "finished_without_pr")
            .count(),
        1
    );
    assert_eq!(sent_webhooks.borrow().len(), 1);
    Ok(())
}

#[test]
fn pre_webhook_herdr_recheck_withholds_delivery_on_working_blocked_or_error() -> TestResult {
    for (label, live_response, expect_err, expect_obsolete) in [
        (
            "working",
            Ok(dispatch_snapshot_json("working", 4, Some(1))),
            false,
            true,
        ),
        (
            "blocked",
            Ok(dispatch_snapshot_json("blocked", 4, Some(1))),
            false,
            false,
        ),
        ("error", Err("herdr unavailable".to_owned()), true, false),
    ] {
        let h = Harness::new(false)?;
        let source = StaticSource(RefCell::new(
            h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
        ));
        let sent_webhooks = Rc::new(RefCell::new(Vec::new()));
        let mut config = h.config()?;
        config.completion_confirm_secs = NonZeroU32::new(60).ok_or("nonzero")?;
        let dispatcher = WorkflowDispatcher {
            config,
            commands: Commands::default(),
            notifications: Box::new(SpyNotifications(Rc::clone(&sent_webhooks))),
        };

        pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
        assert_eq!(
            pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?
                .sent_decisions
                .len(),
            1
        );

        dispatcher.commands.completion.set(Some(1));
        dispatcher.commands.seq.set(3);
        "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
        pass_at(&h, &source, &dispatcher, "2026-12-15T14:12:00Z")?;

        dispatcher
            .commands
            .snapshot_responses
            .borrow_mut()
            .push_back(Ok(dispatch_snapshot_json("done", 3, Some(1))));
        dispatcher
            .commands
            .snapshot_responses
            .borrow_mut()
            .push_back(live_response);

        let result = pass_at(&h, &source, &dispatcher, "2026-12-15T14:13:00Z");
        assert_eq!(
            result.is_err(),
            expect_err,
            "unexpected result for pre-webhook case `{label}`: {result:?}"
        );
        assert!(
            sent_webhooks.borrow().is_empty(),
            "webhook must not be delivered for pre-webhook case `{label}`"
        );

        let persisted = h.store.load_state()?.ok_or("persisted state")?;
        if expect_obsolete {
            assert!(
                !persisted
                    .decisions()
                    .iter()
                    .any(|d| d.kind().as_str() == "finished_without_pr"),
                "working pre-webhook recheck must retire active alert"
            );
            assert!(persisted.history().iter().any(|d| {
                d.kind().as_str() == "finished_without_pr" && d.status() == DecisionStatus::Obsolete
            }));
            assert!(persisted.planning().incidents.active.is_empty());
            assert!(
                !persisted
                    .planning()
                    .executions
                    .get(WORK)
                    .ok_or("execution")?
                    .is_completion_confirmed()
            );
        } else if !expect_err {
            assert!(persisted.planning().incidents.active.is_empty());
            assert!(
                !persisted
                    .planning()
                    .executions
                    .get(WORK)
                    .ok_or("execution")?
                    .is_completion_confirmed()
            );
        }
    }
    Ok(())
}

#[test]
fn pending_finished_without_pr_becomes_obsolete_on_working_resume_without_pr() -> TestResult {
    let h = Harness::new(false)?;
    let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let source = StaticSource(RefCell::new(initial.clone()));
    let mut config = h.config()?;
    config.completion_confirm_secs = NonZeroU32::new(60).ok_or("nonzero")?;

    let silent_dispatcher = WorkflowDispatcher {
        config,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    pass_at(&h, &source, &silent_dispatcher, "2026-12-15T14:00:00Z")?;
    assert_eq!(
        pass_at(&h, &source, &silent_dispatcher, "2026-12-15T14:02:00Z")?
            .sent_decisions
            .len(),
        1
    );

    silent_dispatcher.commands.completion.set(Some(1));
    silent_dispatcher.commands.seq.set(3);
    "done".clone_into(&mut silent_dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &silent_dispatcher, "2026-12-15T14:12:00Z")?;
    pass_at(&h, &source, &silent_dispatcher, "2026-12-15T14:13:00Z")?;

    let mut pending_state = h.store.load_state()?.ok_or("pending state")?;
    pending_state.set_live_adapters(std::slice::from_ref(&initial));
    let pending_alert = pending_state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "finished_without_pr")
        .ok_or("pending finished_without_pr")?
        .clone();
    assert_eq!(pending_alert.status(), DecisionStatus::Pending);
    assert_eq!(pending_state.planning().incidents.active.len(), 1);

    silent_dispatcher.commands.seq.set(4);
    "working".clone_into(&mut silent_dispatcher.commands.status.borrow_mut());
    let working_herdr =
        agent_supervisor_runtime::run::HerdrSource::read_snapshot(&silent_dispatcher.commands)?;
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

    pass_at(&h, &source, &silent_dispatcher, "2026-12-15T14:14:00Z")?;
    let after_pending_resume = h.store.load_state()?.ok_or("after pending resume")?;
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
    assert!(after_pending_resume.planning().incidents.active.is_empty());
    assert!(
        after_pending_resume
            .planning()
            .incidents
            .incidents
            .values()
            .all(|incident| incident.resolved && incident.evidence == Evidence::MissingPullRequest)
    );
    Ok(())
}

#[test]
fn sent_finished_without_pr_becomes_obsolete_on_working_resume_and_re_escalates_on_later_stop()
-> TestResult {
    let h = Harness::new(false)?;
    let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let source = StaticSource(RefCell::new(initial));
    let mut config = h.config()?;
    config.completion_confirm_secs = NonZeroU32::new(60).ok_or("nonzero")?;

    let sent_webhooks = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent_webhooks))),
    };
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    assert_eq!(
        pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?
            .sent_decisions
            .len(),
        1
    );

    {
        let lock = h.lock()?;
        let mut state = lock.load_state()?.ok_or("agent state")?;
        let execution = state.planning().executions.get(WORK).ok_or("execution")?;
        let origin = DecisionId::parse(&execution.decision_id)?;
        state.record_agent_question(
            &origin,
            NonEmptyText::parse("Which validation environment should I use?")?,
        )?;
        lock.save_state(&state)?;
        lock.release()?;
    }

    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:12:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:13:00Z")?;

    let sent_state = h.store.load_state()?.ok_or("sent state")?;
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
    assert_eq!(sent_alert.status(), DecisionStatus::Sent);
    assert_eq!(*sent_webhooks.borrow(), vec!["finished_without_pr"]);
    assert_eq!(sent_state.planning().incidents.active.len(), 1);

    dispatcher.commands.seq.set(4);
    "working".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:14:00Z")?;

    let after_sent_resume = h.store.load_state()?.ok_or("after sent resume")?;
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
    assert!(after_sent_resume.planning().incidents.active.is_empty());

    dispatcher.commands.completion.set(Some(2));
    dispatcher.commands.seq.set(5);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:25:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:26:00Z")?;

    let final_state = h.store.load_state()?.ok_or("final state")?;
    let second_alert = final_state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "finished_without_pr")
        .ok_or("second finished_without_pr")?;
    let context = second_alert.human_context().ok_or("second human context")?;
    assert!(context.question.is_none());

    assert_ne!(second_alert.id(), sent_alert.id());
    assert_eq!(sent_webhooks.borrow().len(), 2);
    assert_eq!(final_state.planning().incidents.active.len(), 1);
    Ok(())
}
