use super::*;

use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, NonEmptyText, Timestamp};
use agent_supervisor_runtime::run::{
    AdapterSource, RunError, RunPolicies, preview_pass, run_pass_with_planning,
};
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup},
    store::{DecisionId, DecisionKind, DecisionRecord, DecisionStatus},
};
use std::cell::RefCell;

struct Source(RefCell<AdapterResult>);
impl AdapterSource for Source {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }
    fn collect(&self, _: Option<&ApiConsumption>, _: Timestamp) -> Result<AdapterResult, RunError> {
        Ok(self.0.borrow().clone())
    }
}

fn pass(
    h: &Harness,
    source: &Source,
    dispatcher: &WorkflowDispatcher<Commands>,
    minute: u8,
) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
    run_pass_with_planning(
        &h.store,
        Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z")).map_err(RunError::Validation)?,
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

#[test]
fn finished_work_keeps_live_binding_and_allows_a_new_issue_update() -> TestResult {
    let h = Harness::new(false)?;
    let source = Source(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    pass(&h, &source, &dispatcher, 0)?;
    assert_eq!(pass(&h, &source, &dispatcher, 2)?.sent_decisions.len(), 1);
    dispatcher.commands.completion.set(Some(1));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    assert!(pass(&h, &source, &dispatcher, 8)?.sent_decisions.is_empty());
    let report = pass(&h, &source, &dispatcher, 14)?;
    let finished = h.store.load_state()?.ok_or("state")?;
    assert!(finished.planning().executions.contains_key(WORK));
    assert!(finished.planning().reservations.is_empty());
    assert_eq!(report.plan.as_ref().ok_or("plan")?.capacity.active.used, 0);
    let alert = finished
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "finished_without_pr")
        .ok_or("completion alert")?;
    assert_eq!(alert.status(), DecisionStatus::Pending);
    assert!(
        alert
            .human_context()
            .and_then(|context| context.question.as_ref())
            .is_none()
    );
    assert!(
        report
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .any(|item| item.candidate.work_id == WORK
                && item.reason == agent_supervisor_planning::Reason::Blocked)
    );
    assert!(report.sent_decisions.is_empty());

    assert_completed_revision_stays_in_place(&h, &source, &dispatcher)?;

    let mut updated = serde_json::to_value(source.0.borrow().clone())?;
    *updated
        .pointer_mut("/tickets/0/updated_at")
        .ok_or("timestamp")? = serde_json::json!("2026-12-15T14:17:00Z");
    *source.0.borrow_mut() = serde_json::from_value(updated)?;
    assert_eq!(pass(&h, &source, &dispatcher, 18)?.sent_decisions.len(), 1);
    dispatcher.commands.completion.set(Some(2));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    assert!(
        pass(&h, &source, &dispatcher, 28)?
            .sent_decisions
            .is_empty()
    );
    assert!(
        pass(&h, &source, &dispatcher, 30)?
            .sent_decisions
            .is_empty()
    );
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

fn assert_completed_revision_stays_in_place(
    h: &Harness,
    source: &Source,
    dispatcher: &WorkflowDispatcher<Commands>,
) -> TestResult {
    dispatcher.commands.pane_output.set(Some(
        "• The changes are already merged. Product acceptance is next.",
    ));
    "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let mut cleanup = SessionCleanup::new(WORK.to_owned(), None);
    cleanup.closed = true;
    cleanup.request = Some(CloseRequest {
        reason: "delivered_without_pr".to_owned(),
        merged_pull_request: None,
    });
    state
        .planning_mut()
        .session_cleanups
        .insert("old-terminal".to_owned(), cleanup);
    lock.save_state(&state)?;
    lock.release()?;
    let preview_at = Timestamp::parse("2026-12-15T14:15:00Z")?;
    let preview = preview_pass(
        &h.store,
        preview_at.clone(),
        &dispatcher.commands,
        &[source],
        &Quota,
        &RunPolicies {
            planning: h.policy.clone(),
            ..RunPolicies::default()
        },
    )?;
    assert!(
        preview.created_decisions.is_empty(),
        "{:?}",
        preview.created_decisions
    );
    assert!(preview.plan.ok_or("plan")?.selected().next().is_none());

    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let event = source
        .0
        .borrow()
        .tickets()
        .first()
        .ok_or("ticket")?
        .event_id();
    let queued_start = DecisionId::parse("already-queued-start")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        queued_start.clone(),
        DecisionKind::parse("issue_start")?,
        vec![event],
        NonEmptyText::parse("Start unchanged ticket")?,
        preview_at,
    )?)?;
    lock.save_state(&state)?;
    lock.release()?;
    let unchanged = pass(h, source, dispatcher, 16)?;
    assert!(unchanged.sent_decisions.is_empty());
    let plan = unchanged.plan.ok_or("plan")?;
    assert!(
        plan.items
            .iter()
            .any(|item| item.candidate.id == queued_start.as_str()
                && item.reason == agent_supervisor_planning::Reason::Blocked)
    );
    Ok(())
}

#[test]
fn closing_workspace_during_unverified_start_releases_issue_on_next_pass() -> TestResult {
    let h = Harness::new(false)?;
    let source = Source(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.start_effective.set(false);
    pass(&h, &source, &dispatcher, 0)?;
    assert!(pass(&h, &source, &dispatcher, 2).is_err());
    let report = pass(&h, &source, &dispatcher, 4)?;
    assert_eq!(report.plan.ok_or("plan")?.capacity.active.used, 1);
    let uncertain = h.store.load_state()?.ok_or("state")?;
    assert!(
        uncertain
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|binding| !binding.verified)
    );
    assert!(
        uncertain
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "dispatch_start_unverified")
    );
    dispatcher.commands.exists.set(false);
    dispatcher.commands.start_effective.set(true);
    assert_eq!(pass(&h, &source, &dispatcher, 6)?.sent_decisions.len(), 1);
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        state
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|binding| binding.verified)
    );
    assert!(
        !state
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "dispatch_start_unverified")
    );
    assert!(state.planning().incidents.active.is_empty());
    Ok(())
}

fn prompt_count(dispatcher: &WorkflowDispatcher<Commands>) -> usize {
    dispatcher
        .commands
        .calls
        .borrow()
        .iter()
        .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
        .count()
}

fn unverified_start_harness()
-> Result<(Harness, Source, WorkflowDispatcher<Commands>), Box<dyn std::error::Error>> {
    let h = Harness::new(false)?;
    let source = Source(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    dispatcher.commands.start_effective.set(false);
    Ok((h, source, dispatcher))
}

fn assert_retired_verified_start(
    state: &agent_supervisor_store::store::MachineState,
    first_incident_id: &str,
) -> TestResult {
    use agent_supervisor_store::incidents::Evidence;

    assert!(
        state
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|execution| execution.verified)
    );
    assert!(
        !state
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "dispatch_start_unverified")
    );
    let retired = state
        .history()
        .iter()
        .find(|decision| decision.kind().as_str() == "dispatch_start_unverified")
        .ok_or("retired start alert in history")?;
    assert_eq!(retired.status(), DecisionStatus::Obsolete);
    assert_eq!(
        retired
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .map(agent_supervisor_domain::NonEmptyText::as_str),
        Some("Agent start verified")
    );
    assert!(state.planning().incidents.active.is_empty());
    let resolved = state
        .planning()
        .incidents
        .incidents
        .get(first_incident_id)
        .ok_or("preserved incident history")?;
    assert!(resolved.resolved);
    assert_eq!(resolved.evidence, Evidence::StartUnverified);
    assert_eq!(resolved.blocked_seconds, 0);
    assert_eq!(resolved.unobserved_gap_seconds, 0);
    assert_eq!(resolved.elapsed_seconds(), 120);
    assert_eq!(resolved.last_seen.as_str(), "2026-12-15T14:06:00Z");
    Ok(())
}

#[test]
fn late_start_retires_start_alert_resolves_incident_and_allows_independent_later_episode()
-> TestResult {
    use agent_supervisor_store::incidents::Evidence;

    let (h, source, dispatcher) = unverified_start_harness()?;
    pass(&h, &source, &dispatcher, 0)?;
    assert!(pass(&h, &source, &dispatcher, 2).is_err());

    let at_4 = pass(&h, &source, &dispatcher, 4)?;
    assert!(at_4.sent_decisions.is_empty());
    let unverified = h.store.load_state()?.ok_or("state at +4")?;
    assert!(
        unverified
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|execution| execution.submitted && !execution.verified)
    );
    assert_eq!(
        unverified
            .decisions()
            .iter()
            .filter(|decision| decision.kind().as_str() == "dispatch_start_unverified")
            .count(),
        1
    );
    assert_eq!(unverified.planning().incidents.active.len(), 1);
    let first_incident_id = unverified
        .planning()
        .incidents
        .active
        .get(WORK)
        .ok_or("active start incident")?
        .clone();
    assert_eq!(
        unverified
            .planning()
            .incidents
            .incidents
            .get(&first_incident_id)
            .map(|incident| (incident.evidence, incident.resolved)),
        Some((Evidence::StartUnverified, false))
    );

    dispatcher.commands.seq.set(2);
    "working".clone_into(&mut dispatcher.commands.status.borrow_mut());
    for minute in [6, 8] {
        assert!(
            pass(&h, &source, &dispatcher, minute)?
                .sent_decisions
                .is_empty()
        );
        let reloaded = h.store.load_state()?.ok_or("reloaded state")?;
        assert_retired_verified_start(&reloaded, &first_incident_id)?;
        assert_eq!(prompt_count(&dispatcher), 1);
    }

    dispatcher.commands.seq.set(3);
    "blocked".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass(&h, &source, &dispatcher, 10)?;
    let later = h.store.load_state()?.ok_or("state after later failure")?;
    assert_eq!(later.planning().incidents.active.len(), 1);
    assert_eq!(later.planning().incidents.incidents.len(), 2);
    let second_incident_id = later
        .planning()
        .incidents
        .active
        .get(WORK)
        .ok_or("new active incident")?;
    assert_ne!(second_incident_id, &first_incident_id);
    assert!(
        later
            .planning()
            .incidents
            .incidents
            .get(&first_incident_id)
            .is_some_and(|incident| incident.resolved)
    );
    assert!(
        later
            .planning()
            .incidents
            .incidents
            .get(second_incident_id)
            .is_some_and(|incident| !incident.resolved && incident.evidence == Evidence::Unknown)
    );
    Ok(())
}

#[test]
fn genuinely_unverified_start_stays_visible_and_second_unverified_attempt_opens_new_episode()
-> TestResult {
    use agent_supervisor_store::incidents::Evidence;

    let (h, source, dispatcher) = unverified_start_harness()?;
    pass(&h, &source, &dispatcher, 0)?;
    assert!(pass(&h, &source, &dispatcher, 2).is_err());

    pass(&h, &source, &dispatcher, 4)?;
    pass(&h, &source, &dispatcher, 6)?;
    let still_unverified = h.store.load_state()?.ok_or("still unverified")?;
    let first_alert_id = still_unverified
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "dispatch_start_unverified")
        .ok_or("first start alert")?
        .id()
        .clone();
    let first_incident_id = still_unverified
        .planning()
        .incidents
        .active
        .get(WORK)
        .ok_or("first active incident")?
        .clone();
    let first_incident = still_unverified
        .planning()
        .incidents
        .incidents
        .get(&first_incident_id)
        .ok_or("first incident")?;
    assert!(!first_incident.resolved);
    assert_eq!(first_incident.blocked_seconds, 120);

    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    assert!(pass(&h, &source, &dispatcher, 8).is_err());

    pass(&h, &source, &dispatcher, 10)?;
    let second_unverified = h.store.load_state()?.ok_or("second unverified")?;
    let active_alerts: Vec<_> = second_unverified
        .decisions()
        .iter()
        .filter(|decision| decision.kind().as_str() == "dispatch_start_unverified")
        .collect();
    assert_eq!(active_alerts.len(), 1);
    assert_ne!(
        active_alerts.first().map(|decision| decision.id()),
        Some(&first_alert_id)
    );
    assert!(
        second_unverified
            .historical_decision(&first_alert_id)
            .is_some()
    );
    assert_eq!(second_unverified.planning().incidents.active.len(), 1);
    assert_eq!(second_unverified.planning().incidents.incidents.len(), 2);
    let second_incident_id = second_unverified
        .planning()
        .incidents
        .active
        .get(WORK)
        .ok_or("second active incident")?
        .clone();
    assert_ne!(second_incident_id, first_incident_id);
    assert!(
        second_unverified
            .planning()
            .incidents
            .incidents
            .get(&second_incident_id)
            .is_some_and(
                |incident| !incident.resolved && incident.evidence == Evidence::StartUnverified
            )
    );

    dispatcher.commands.seq.set(2);
    "working".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass(&h, &source, &dispatcher, 12)?;
    let resolved = h.store.load_state()?.ok_or("resolved second attempt")?;
    assert!(
        !resolved
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "dispatch_start_unverified")
    );
    assert!(resolved.planning().incidents.active.is_empty());
    assert_eq!(resolved.planning().incidents.incidents.len(), 2);
    assert!(
        resolved
            .planning()
            .incidents
            .incidents
            .values()
            .all(|incident| incident.resolved && incident.evidence == Evidence::StartUnverified)
    );
    assert_eq!(prompt_count(&dispatcher), 2);
    Ok(())
}

#[test]
fn late_start_retires_legacy_unverified_start_alert_without_duplicating() -> TestResult {
    use agent_supervisor_domain::NonEmptyText;
    use agent_supervisor_store::{
        derive_decision_id,
        store::{DecisionId, DecisionKind, DecisionRecord},
    };

    let h = Harness::new(false)?;
    let source = Source(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    dispatcher.commands.start_effective.set(false);

    pass(&h, &source, &dispatcher, 0)?;
    assert!(pass(&h, &source, &dispatcher, 2).is_err());

    let lock = h.lock()?;
    let mut persisted = lock.load_state()?.ok_or("state")?;
    let origin_id = persisted
        .planning()
        .executions
        .get(WORK)
        .ok_or("execution")?
        .decision_id
        .clone();
    let origin = persisted
        .find_decision(&DecisionId::parse(&origin_id)?)
        .ok_or("origin")?
        .clone();
    let kind = DecisionKind::parse("dispatch_start_unverified")?;
    let legacy_alert_id = derive_decision_id(&kind, origin.event_ids())?;
    persisted.insert_pending_decision(DecisionRecord::new_pending(
        legacy_alert_id.clone(),
        kind,
        origin.event_ids().to_vec(),
        NonEmptyText::parse("Legacy unverified start alert")?,
        Timestamp::parse("2026-12-15T14:03:00Z")?,
    )?)?;
    lock.save_state(&persisted)?;
    lock.release()?;

    pass(&h, &source, &dispatcher, 4)?;
    let at_4 = h.store.load_state()?.ok_or("state at +4")?;
    assert_eq!(
        at_4.decisions()
            .iter()
            .filter(|decision| decision.kind().as_str() == "dispatch_start_unverified")
            .count(),
        1
    );
    assert!(at_4.active_decision(&legacy_alert_id).is_some());
    assert_eq!(at_4.planning().incidents.active.len(), 1);

    dispatcher.commands.seq.set(2);
    "working".clone_into(&mut dispatcher.commands.status.borrow_mut());
    pass(&h, &source, &dispatcher, 6)?;
    let at_6 = h.store.load_state()?.ok_or("state at +6")?;
    assert!(at_6.active_decision(&legacy_alert_id).is_none());
    let retired = at_6
        .historical_decision(&legacy_alert_id)
        .ok_or("retired legacy alert")?;
    assert_eq!(retired.status(), DecisionStatus::Obsolete);
    assert_eq!(
        retired
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .map(NonEmptyText::as_str),
        Some("Agent start verified")
    );
    assert!(at_6.planning().incidents.active.is_empty());
    Ok(())
}
