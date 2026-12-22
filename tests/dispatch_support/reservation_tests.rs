use super::*;

use agent_supervisor::{
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    run::{AdapterSource, HerdrSource, RunError, RunPolicies, run_pass_with_planning},
    state::{AdapterId, AdapterResult, ApiConsumption, Timestamp},
};
use std::cell::RefCell;

struct Herdr;
impl HerdrSource for Herdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!("../fixtures/herdr/snapshot_no_agents.json"))
    }
}

struct ObservedHerdr(HerdrSnapshot);
impl HerdrSource for ObservedHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.0.clone())
    }
}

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
    dispatcher: &dyn WakeupDispatcher,
    minute: u8,
) -> Result<agent_supervisor::run::RunReport, RunError> {
    run_pass_with_planning(
        &h.store,
        Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z")).map_err(RunError::Validation)?,
        &Herdr,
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
fn finished_work_stays_reserved_until_an_update_or_explicit_release() -> TestResult {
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
    assert!(
        finished
            .planning()
            .reservations
            .get(WORK)
            .is_some_and(|reservation| !reservation.active)
    );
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
            .any(|item| item.reason == agent_supervisor::plan::Reason::Reserved)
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
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["release-reservation", WORK, "--state-dir"])
        .arg(h.store.paths().root())
        .args(["--at", "2026-12-15T14:29:00Z"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(pass(&h, &source, &dispatcher, 30)?.sent_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
            .count(),
        3
    );
    Ok(())
}

#[test]
fn completed_pr_reservations_and_executions_are_retired_without_reappearing() -> TestResult {
    let mut h = Harness::new(true)?;
    let pr = h
        .state
        .adapter(AdapterId::Github)
        .and_then(|adapter| adapter.pull_requests().first())
        .ok_or("PR")?;
    h.candidate.work_id = format!("pr:{}", pr.key());
    h.state.planning_mut().reservations.clear();
    let source = Source(RefCell::new(
        h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone(),
    ));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;
    dispatcher.commands.completion.set(Some(1));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    dispatcher.recover(&lock, &mut h.state, &now()?)?;
    assert!(
        h.state
            .planning()
            .reservations
            .get(&h.candidate.work_id)
            .is_some_and(|reservation| !reservation.active)
    );
    lock.save_state(&h.state)?;
    lock.release()?;
    for minute in [14, 28, 42] {
        pass(&h, &source, &DisabledWakeupDispatcher, minute)?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert!(state.planning().reservations.is_empty());
        assert!(state.planning().executions.is_empty());
        assert!(
            state
                .find_decision(&h.batch.decisions.first().ok_or("decision")?.id().clone())
                .is_some_and(|decision| decision.status() == DecisionStatus::Obsolete)
        );
    }
    Ok(())
}

#[test]
fn observed_session_status_controls_retirement_of_inactive_reservations() -> TestResult {
    for mode in [
        "session", "working", "blocked", "unknown", "terminal", "idle", "done",
    ] {
        let mut h = Harness::new(false)?;
        let reservation = h
            .state
            .planning_mut()
            .reservations
            .get_mut(WORK)
            .ok_or("reservation")?;
        reservation.active = false;
        reservation.delivery = agent_supervisor::plan::ReservationDelivery::Dispatched;
        let mut observed = serde_json::to_value(Herdr.read_snapshot()?)?;
        if mode != "session" {
            observed = serde_json::to_value(parse_snapshot_str(include_str!(
                "../fixtures/herdr/snapshot_mixed_statuses.json"
            ))?)?;
            let status = if mode == "terminal" { "working" } else { mode };
            let agent = observed
                .get_mut("agents")
                .and_then(serde_json::Value::as_array_mut)
                .and_then(|agents| {
                    agents.iter_mut().find(|agent| {
                        agent.get("status").and_then(serde_json::Value::as_str) == Some(status)
                    })
                })
                .ok_or("agent")?;
            if mode == "terminal" {
                h.state.planning_mut().executions.insert(
                    WORK.to_owned(),
                    agent_supervisor::run::dispatch::Execution {
                        decision_id: h.candidate.id.clone(),
                        workflow: "ticket".into(),
                        step: "start".into(),
                        terminal_id: agent
                            .get("terminal_id")
                            .and_then(serde_json::Value::as_str)
                            .ok_or("terminal")?
                            .into(),
                        before_seq: 0,
                        before_completion: None,
                        submitted: true,
                        verified: true,
                        expects_pr: true,
                    },
                );
            } else {
                *agent.get_mut("issue_key").ok_or("issue key")? = serde_json::json!(WORK);
            }
        }
        *observed
            .get_mut("active_issue_sessions")
            .ok_or("sessions")? = serde_json::json!([WORK]);
        let herdr = ObservedHerdr(serde_json::from_value(observed)?);
        let mut updated =
            serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
        *updated
            .pointer_mut("/tickets/0/updated_at")
            .ok_or("timestamp")? = serde_json::json!("2026-12-15T14:15:00Z");
        let source = Source(RefCell::new(serde_json::from_value(updated)?));
        let lock = h.lock()?;
        lock.save_state(&h.state)?;
        lock.release()?;
        run_pass_with_planning(
            &h.store,
            Timestamp::parse("2026-12-15T14:16:00Z")?,
            &herdr,
            &[&source],
            &Quota,
            &DisabledWakeupDispatcher,
            &RunPolicies {
                planning: h.policy.clone(),
                ..RunPolicies::default()
            },
        )?;
        assert_eq!(
            h.store
                .load_state()?
                .ok_or("state")?
                .planning()
                .reservations
                .contains_key(WORK),
            !matches!(mode, "idle" | "done"),
            "{mode}"
        );
    }
    Ok(())
}
