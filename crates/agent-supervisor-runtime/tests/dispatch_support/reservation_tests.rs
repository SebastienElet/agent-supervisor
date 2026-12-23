use super::*;

use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, Timestamp};
use agent_supervisor_runtime::run::{AdapterSource, RunError, RunPolicies, run_pass_with_planning};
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
    let report = pass(&h, &source, &dispatcher, 14)?;
    let finished = h.store.load_state()?.ok_or("state")?;
    assert!(finished.planning().executions.contains_key(WORK));
    assert!(finished.planning().reservations.is_empty());
    assert_eq!(report.plan.as_ref().ok_or("plan")?.capacity.active.used, 0);
    assert!(
        finished
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "finished_without_pr")
    );
    assert!(
        report
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .any(|item| item.reason == agent_supervisor_planning::Reason::ActiveSession)
    );
    assert!(report.sent_decisions.is_empty());

    let mut updated = serde_json::to_value(source.0.borrow().clone())?;
    *updated
        .pointer_mut("/tickets/0/updated_at")
        .ok_or("timestamp")? = serde_json::json!("2026-12-15T14:15:00Z");
    *source.0.borrow_mut() = serde_json::from_value(updated)?;
    assert_eq!(pass(&h, &source, &dispatcher, 16)?.sent_decisions.len(), 1);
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
