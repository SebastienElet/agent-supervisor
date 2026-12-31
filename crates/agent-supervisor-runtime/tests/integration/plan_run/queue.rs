use std::{cell::Cell, error::Error};

use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, WakeupOutcome, dispatch::Execution, run_pass_with_planning,
};
use agent_supervisor_store::store::{RunLockAcquisition, StateStore};
use serde_json::json;

use crate::runtime_support::{codexbar::StubCodexbar, herdr::StaticHerdr, ts};

use super::{Dispatcher, Harness, Source};

fn agents() -> Result<StaticHerdr, Box<dyn Error>> {
    let agents: Vec<_> = ["working", "unknown", "blocked"].into_iter().enumerate().map(|(id, status)| json!({
        "terminal_id":format!("term-{id}"), "workspace_id":"w1", "tab_id":"w1:t1", "pane_id":format!("pane-{id}"),
        "agent":"codex", "status":status, "focused":false, "revision":1, "state_change_seq":1, "completion_seq":null,
        "issue_key":null
    })).collect();
    Ok(StaticHerdr::from_snapshot(serde_json::from_value(json!({
        "schema_version":1, "herdr_version":"0.9.5", "protocol":22,
        "counters":{"workspaces":1,"tabs":1,"panes":3,"agents":3,"idle":0,"working":1,"blocked":1,"done":0,"unknown":1},
        "agents":agents, "active_issue_sessions":[]
    }))?))
}

fn bind_execution(
    store: &StateStore,
    work_id: &str,
    terminal_id: &str,
) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state.planning_mut().executions.insert(
        work_id.to_owned(),
        Execution {
            profile: None,
            decision_id: format!("decision-{terminal_id}"),
            workflow: "ticket".into(),
            step: "start".into(),
            terminal_id: terminal_id.to_owned(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

#[test]
fn run_counts_supervisor_unknown_and_blocked_sessions_as_active() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let herdr = agents()?;
    let codexbar = StubCodexbar::codex_eligible();
    h.pass(0, &source, &DisabledWakeupDispatcher)?;
    for id in 0..3 {
        bind_execution(&h.store, &format!("other/repo#{id}"), &format!("term-{id}"))?;
    }
    let report = run_pass_with_planning(
        &h.store,
        ts("2026-12-15T14:02:00Z")?,
        &herdr,
        &[&source],
        &codexbar,
        &DisabledWakeupDispatcher,
        &h.policies,
    )?;
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 3);
    assert_eq!(plan.capacity.manual, 0);
    assert!(
        plan.items
            .iter()
            .all(|item| item.reason == Reason::ActiveCapacity)
    );
    assert_eq!(dispatcher.calls.get(), 0);
    Ok(())
}

#[test]
fn repository_capacity_tracks_live_agent_repository_and_releases_when_closed()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = DisabledWakeupDispatcher;
    let herdr = StaticHerdr::from_snapshot(serde_json::from_value(json!({
        "schema_version":1,"herdr_version":"0.9.5","protocol":22,
        "counters":{"workspaces":1,"tabs":1,"panes":1,"agents":1,"idle":0,"working":1,"blocked":0,"done":0,"unknown":0},
        "agents":[{"terminal_id":"managed-terminal","workspace_id":"workspace","tab_id":"tab","pane_id":"pane","agent":"codex","status":"working","focused":false,"revision":1,"state_change_seq":1,"completion_seq":null,"issue_key":null,"repository":"acme-corp/service"}],"active_issue_sessions":[]
    }))?);
    let codexbar = StubCodexbar::codex_eligible();
    h.pass(0, &source, &dispatcher)?;
    bind_execution(&h.store, "acme-corp/service#99", "managed-terminal")?;
    let report = run_pass_with_planning(
        &h.store,
        ts("2026-12-15T14:02:00Z")?,
        &herdr,
        &[&source],
        &codexbar,
        &dispatcher,
        &h.policies,
    )?;
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.manual, 0);
    assert_eq!(
        plan.capacity
            .repositories
            .get(&RepositoryId::parse("acme-corp/service")?)
            .ok_or("repository")?
            .used,
        1
    );
    assert_eq!(
        plan.items.first().ok_or("candidate")?.reason,
        Reason::RepositoryCapacity
    );
    let plan = h.pass(4, &source, &dispatcher)?.plan.ok_or("plan")?;
    assert_eq!(
        plan.capacity
            .repositories
            .get(&RepositoryId::parse("acme-corp/service")?)
            .ok_or("repository")?
            .used,
        0
    );
    assert_eq!(
        plan.items.first().ok_or("candidate")?.reason,
        Reason::Selected
    );
    Ok(())
}
