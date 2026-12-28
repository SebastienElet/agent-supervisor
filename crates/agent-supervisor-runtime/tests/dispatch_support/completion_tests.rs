use std::{
    cell::{Cell, RefCell},
    num::NonZeroU32,
    rc::Rc,
};

use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, NonEmptyText, Timestamp};
use agent_supervisor_runtime::run::{
    AdapterSource, DegradedScopes, DisabledWakeupDispatcher, HerdrSource, ReevaluationOutcome,
    RunError, RunPolicies, WakeupBatch, WakeupDispatcher, WakeupOutcome,
    dispatch::WorkflowDispatcher, evaluate_pending_decision_with_herdr, run_pass_with_planning,
};
use agent_supervisor_store::{
    incidents::Evidence,
    store::{DecisionId, DecisionRecord, DecisionStatus},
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

struct PaneOutput<'a> {
    commands: &'a Commands,
    output: Option<&'a str>,
    reads: Cell<usize>,
}

impl HerdrSource for PaneOutput<'_> {
    fn read_snapshot(
        &self,
    ) -> Result<
        agent_supervisor_process::herdr::HerdrSnapshot,
        agent_supervisor_process::herdr::HerdrError,
    > {
        self.commands.read_snapshot()
    }

    fn read_recent_agent_output(
        &self,
        agent: &agent_supervisor_process::herdr::AgentSnapshot,
    ) -> Option<String> {
        assert_eq!(agent.pane_id().as_str(), "pane-1");
        assert_eq!(agent.terminal_id().as_str(), "term-1");
        self.reads.set(self.reads.get() + 1);
        self.output.map(str::to_owned)
    }
}

fn pass_with_pane(
    h: &Harness,
    source: &StaticSource,
    dispatcher: &WorkflowDispatcher<Commands>,
    pane: &PaneOutput<'_>,
    timestamp: &str,
) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
    run_pass_with_planning(
        &h.store,
        Timestamp::parse(timestamp).map_err(RunError::Validation)?,
        pane,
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
fn stopped_agent_without_pr_records_local_incident_after_confirmation_period() -> TestResult {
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

    let report = pass_at(&h, &source, &dispatcher, "2026-12-15T14:14:00Z")?;
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert!(plan.items.iter().all(|item| {
        item.candidate.work_id != WORK
            || item.reason != agent_supervisor_planning::Reason::ActiveSession
    }));
    let confirmed = h.store.load_state()?.ok_or("confirmed state")?;
    let alerts: Vec<_> = confirmed
        .decisions()
        .iter()
        .filter(|d| d.kind().as_str() == "finished_without_pr")
        .collect();
    assert_eq!(alerts.len(), 1);
    assert_eq!(
        alerts.first().map(|d| d.status()),
        Some(DecisionStatus::Pending)
    );
    assert!(sent_webhooks.borrow().is_empty());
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
    assert!(sent_webhooks.borrow().is_empty());
    Ok(())
}

#[test]
fn work_without_a_question_does_not_run_the_webhook_recheck() -> TestResult {
    let h = Harness::new(false)?;
    let source = StaticSource(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let alerts = Rc::new(RefCell::new(Vec::new()));
    let mut config = h.config()?;
    config.completion_confirm_secs = NonZeroU32::new(60).ok_or("nonzero")?;
    let dispatcher = WorkflowDispatcher {
        config,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&alerts))),
    };
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?;
    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:12:00Z")?;
    dispatcher.commands.snapshot_responses.borrow_mut().extend([
        Ok(dispatch_snapshot_json("done", 3, Some(1))),
        Err("unexpected extra Herdr read".to_owned()),
    ]);
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:13:00Z")?;
    assert!(alerts.borrow().is_empty());
    assert_eq!(dispatcher.commands.snapshot_responses.borrow().len(), 1);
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
fn unfinished_incident_reopens_on_later_stop_without_repeating_the_question() -> TestResult {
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
    let pane = PaneOutput {
        commands: &dispatcher.commands,
        output: Some("• A different question from the terminal?"),
        reads: Cell::new(0),
    };
    pass_with_pane(&h, &source, &dispatcher, &pane, "2026-12-15T14:13:00Z")?;
    assert_eq!(pane.reads.get(), 0);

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
    assert_eq!(sent_alert.status(), DecisionStatus::Pending);
    assert_eq!(*sent_webhooks.borrow(), vec!["agent_question"]);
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
    assert!(context.question.is_some());

    assert_ne!(second_alert.id(), sent_alert.id());
    assert_eq!(sent_webhooks.borrow().len(), 1);
    assert_eq!(final_state.planning().incidents.active.len(), 1);
    Ok(())
}

#[test]
fn existing_completion_alerts_get_a_question_without_changing_status_or_resending() -> TestResult {
    for expected in [
        DecisionStatus::Pending,
        DecisionStatus::Sent,
        DecisionStatus::AwaitingHuman,
    ] {
        let h = Harness::new(false)?;
        let source = StaticSource(RefCell::new(
            h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
        ));
        let mut config = h.config()?;
        config.completion_confirm_secs = NonZeroU32::new(60).ok_or("confirmation period")?;
        let sent = Rc::new(RefCell::new(Vec::new()));
        let dispatcher = WorkflowDispatcher {
            config,
            commands: Commands::default(),
            notifications: Box::new(SpyNotifications(Rc::clone(&sent))),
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
        pass_at(&h, &source, &dispatcher, "2026-12-15T14:13:00Z")?;

        let lock = h.lock()?;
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
            state.mark_decision_sent_via(
                &id,
                at.clone(),
                agent_supervisor_store::store::DeliveryChannel::Webhook,
            )?;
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

        assert_missing_output_is_harmless(&h, &source, &dispatcher, before)?;

        let pane = PaneOutput {
            commands: &dispatcher.commands,
            output: Some(
                "› User prompt\n• An earlier turn.\n• Which target should I use?\n──\n› Suggested prompt",
            ),
            reads: Cell::new(0),
        };
        let report = pass_with_pane(&h, &source, &dispatcher, &pane, "2026-12-15T14:15:00Z")?;
        assert_eq!(
            report.sent_decisions.len(),
            usize::from(expected == DecisionStatus::Pending)
        );
        assert_eq!(pane.reads.get(), 1);
        let persisted = h.store.load_state()?.ok_or("state after backfill")?;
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
            sent.borrow().len(),
            usize::from(expected == DecisionStatus::Pending)
        );

        let report = pass_with_pane(&h, &source, &dispatcher, &pane, "2026-12-15T14:16:00Z")?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(pane.reads.get(), 1);
    }
    Ok(())
}

fn assert_missing_output_is_harmless(
    h: &Harness,
    source: &StaticSource,
    dispatcher: &WorkflowDispatcher<Commands>,
    before: &agent_supervisor_store::store::DecisionRecord,
) -> TestResult {
    let unavailable = PaneOutput {
        commands: &dispatcher.commands,
        output: None,
        reads: Cell::new(0),
    };
    let report = pass_with_pane(h, source, dispatcher, &unavailable, "2026-12-15T14:14:00Z")?;
    assert!(report.sent_decisions.is_empty());
    assert!(unavailable.reads.get() > 0);
    let persisted = h.store.load_state()?.ok_or("state after read failure")?;
    assert_eq!(persisted.active_decision(before.id()), Some(before));
    Ok(())
}

#[test]
fn blocked_session_notification_can_include_its_last_agent_question() -> TestResult {
    let h = Harness::new(false)?;
    let source = StaticSource(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let sent = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent))),
    };
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?;
    "blocked".clone_into(&mut dispatcher.commands.status.borrow_mut());
    dispatcher.commands.seq.set(3);
    dispatcher
        .commands
        .pane_output
        .set(Some("• The local build is still running."));
    let waiting = pass_at(&h, &source, &dispatcher, "2026-12-15T14:12:00Z")?;
    assert!(waiting.sent_decisions.is_empty());
    assert!(sent.borrow().is_empty());
    let pane = PaneOutput {
        commands: &dispatcher.commands,
        output: Some("• Which validation step is required?"),
        reads: Cell::new(0),
    };
    pass_with_pane(&h, &source, &dispatcher, &pane, "2026-12-15T14:14:00Z")?;
    let state = h.store.load_state()?.ok_or("state")?;
    let decision = state
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "declared_blocked")
        .ok_or("blocked notification")?;
    let question = decision
        .human_context()
        .and_then(|context| context.question.as_ref());
    assert_eq!(
        question.map(NonEmptyText::as_str),
        Some("Which validation step is required?")
    );
    assert_eq!(pane.reads.get(), 1);
    Ok(())
}

#[test]
fn a_question_on_a_handled_launch_creates_one_operator_notification() -> TestResult {
    let h = Harness::new(false)?;
    let source = StaticSource(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let sent = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent))),
    };
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?;

    let lock = h.lock()?;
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

    "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:14:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:16:00Z")?;
    assert_eq!(*sent.borrow(), vec!["agent_question"]);
    let state = h.store.load_state()?.ok_or("state")?;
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
    let h = Harness::new(false)?;
    let source = StaticSource(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let sent = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent))),
    };
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?;
    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    dispatcher.commands.pane_output.set(Some(
        "• The options use different inputs. Which input should I use?",
    ));
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:15:00Z")?;
    assert_eq!(*sent.borrow(), vec!["agent_question"]);

    dispatcher.commands.exists.set(false);
    for at in ["2026-12-15T14:27:00Z", "2026-12-15T14:45:00Z"] {
        let report = pass_at(&h, &source, &dispatcher, at)?;
        assert!(report.sent_decisions.is_empty());
    }
    assert_eq!(*sent.borrow(), vec!["agent_question"]);
    assert_eq!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
            .count(),
        1,
    );
    Ok(())
}

#[test]
fn a_question_recorded_on_the_completion_alert_survives_loss_of_the_agent() -> TestResult {
    let h = Harness::new(false)?;
    let source = StaticSource(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let mut config = h.config()?;
    config.completion_confirm_secs = NonZeroU32::new(120).ok_or("nonzero")?;
    let dispatcher = WorkflowDispatcher {
        config,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    for at in ["2026-12-15T14:00:00Z", "2026-12-15T14:02:00Z"] {
        pass_at(&h, &source, &dispatcher, at)?;
    }
    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    for at in ["2026-12-15T14:12:00Z", "2026-12-15T14:15:00Z"] {
        pass_at(&h, &source, &dispatcher, at)?;
    }
    let lock = h.lock()?;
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
        agent_supervisor_store::store::HumanDecisionContext {
            work_id: NonEmptyText::parse(WORK)?,
            question: Some(NonEmptyText::parse("Can you validate the result?")?),
        },
    )?;
    lock.save_state(&state)?;
    lock.release()?;
    dispatcher.commands.exists.set(false);

    for at in ["2026-12-15T14:25:00Z", "2026-12-15T14:35:00Z"] {
        let report = pass_at(&h, &source, &dispatcher, at)?;
        assert!(
            report.sent_decisions.is_empty(),
            "{:?}",
            report.sent_decisions
        );
        assert!(
            h.store
                .load_state()?
                .ok_or("state")?
                .active_decision(&alert)
                .is_some()
        );
    }
    Ok(())
}

#[test]
fn unfinished_ticket_resumes_after_closed_sessions_with_a_persisted_start_limit() -> TestResult {
    let h = Harness::new(false)?;
    let source = StaticSource(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let alerts = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&alerts))),
    };
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    for (at, expected_starts) in [
        ("2026-12-15T14:02:00Z", 1),
        ("2026-12-15T14:04:00Z", 1),
        ("2026-12-15T14:06:00Z", 1),
        ("2026-12-15T14:08:00Z", 0),
    ] {
        assert_eq!(
            pass_at(&h, &source, &dispatcher, at)?.sent_decisions.len(),
            expected_starts,
            "{at}"
        );
        dispatcher.commands.exists.set(false);
        "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
    }
    let final_pass = pass_at(&h, &source, &dispatcher, "2026-12-15T14:45:00Z")?;
    assert!(final_pass.sent_decisions.is_empty());
    assert!(alerts.borrow().is_empty());
    assert_eq!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| { args.get(1).is_some_and(|arg| arg == "prompt") })
            .count(),
        3
    );
    Ok(())
}

fn save_origin_question(
    store: &agent_supervisor_store::store::StateStore,
    work: &str,
    question: &str,
) -> TestResult {
    let mut state = store.load_state()?.ok_or("state")?;
    let origin_id = state
        .planning()
        .executions
        .get(work)
        .ok_or("execution")?
        .decision_id
        .clone();
    state.record_agent_question(
        &DecisionId::parse(&origin_id)?,
        NonEmptyText::parse(question)?,
    )?;
    let agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) =
        store.try_acquire_run_lock()?
    else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

#[test]
fn prerequisite_wait_question_on_blocked_ticket_auto_resolves_and_resumes_when_unblocked()
-> TestResult {
    let h = Harness::new(false)?;
    let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let set_dependency = |state: &str| -> Result<AdapterResult, Box<dyn std::error::Error>> {
        let mut raw = serde_json::to_value(&initial)?;
        *raw.pointer_mut("/tickets/0/scheduling/dependencies")
            .ok_or("dependencies")? = json!([
            {"key": "acme-corp/service#2", "resolution": state, "forge_lookup": false}
        ]);
        Ok(serde_json::from_value(raw)?)
    };
    let source = StaticSource(RefCell::new(initial.clone()));
    let sent = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent))),
    };

    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    assert_eq!(
        pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?
            .sent_decisions
            .len(),
        1
    );

    *source.0.borrow_mut() = set_dependency("open")?;
    save_origin_question(
        &h.store,
        WORK,
        "Prerequisite acme-corp/service#2 is still Todo; should I wait for #2 or deliver it in the same PR?",
    )?;

    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    dispatcher.commands.pane_output.set(Some(
        "• Prerequisite acme-corp/service#2 is not on main yet. Should I wait for #2 or deliver it in the same PR?",
    ));

    let blocked_pass = pass_at(&h, &source, &dispatcher, "2026-12-15T14:15:00Z")?;
    assert!(
        sent.borrow().is_empty(),
        "sent notifications: {:?}",
        sent.borrow()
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

    let confirmed = pass_at(&h, &source, &dispatcher, "2026-12-15T14:26:00Z")?;
    assert!(
        sent.borrow().is_empty(),
        "sent notifications: {:?}",
        sent.borrow()
    );
    assert!(confirmed.sent_decisions.is_empty());
    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    assert!(
        persisted
            .decisions()
            .iter()
            .all(|d| !matches!(d.kind().as_str(), "agent_question" | "finished_without_pr")),
        "unexpected alerts: {:?}",
        persisted.decisions()
    );
    assert!(persisted.planning().incidents.active.is_empty());

    *source.0.borrow_mut() = set_dependency("completed")?;
    let unblocked = pass_at(&h, &source, &dispatcher, "2026-12-15T14:30:00Z")?;
    assert!(
        sent.borrow().is_empty(),
        "sent notifications: {:?}",
        sent.borrow()
    );
    assert_eq!(unblocked.sent_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
            .count(),
        2
    );
    Ok(())
}

#[test]
fn unrelated_question_on_blocked_ticket_is_still_sent_to_the_operator() -> TestResult {
    let h = Harness::new(false)?;
    let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let mut raw = serde_json::to_value(&initial)?;
    *raw.pointer_mut("/tickets/0/scheduling/dependencies")
        .ok_or("dependencies")? = json!([
        {"key": "acme-corp/service#2", "resolution": "open", "forge_lookup": false}
    ]);
    let blocked: AdapterResult = serde_json::from_value(raw)?;
    let source = StaticSource(RefCell::new(initial));
    let sent = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent))),
    };

    pass_at(&h, &source, &dispatcher, "2026-12-15T14:00:00Z")?;
    pass_at(&h, &source, &dispatcher, "2026-12-15T14:02:00Z")?;

    *source.0.borrow_mut() = blocked;
    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    dispatcher.commands.pane_output.set(Some(
        "• Should we drop the legacy v1 endpoint or keep it deprecated?",
    ));

    pass_at(&h, &source, &dispatcher, "2026-12-15T14:15:00Z")?;
    assert_eq!(*sent.borrow(), vec!["agent_question"]);
    Ok(())
}
