use std::{cell::Cell, error::Error};

use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::{WakeupOutcome, run_pass_with_planning};
use serde_json::json;

use crate::runtime_support::{codexbar::StubCodexbar, herdr::StaticHerdr, ts};

use super::{Dispatcher, Harness, Source};

fn manual_herdr_snapshot() -> Result<StaticHerdr, Box<dyn Error>> {
    let agents: Vec<_> = (0..9)
        .map(|id| {
            let repo = if id < 4 {
                "acme-corp/service"
            } else {
                "other-org/other-repo"
            };
            let issue_key = match id {
                0 => Some("acme-corp/service#1"),
                8 => Some("other-org/other-repo#99"),
                _ => None,
            };
            json!({
                "terminal_id": format!("manual-{id}"),
                "workspace_id": format!("w{id}"),
                "tab_id": format!("w{id}:t1"),
                "pane_id": format!("pane-{id}"),
                "agent": "codex",
                "status": if id == 8 { "idle" } else if id % 2 == 0 { "working" } else { "unknown" },
                "focused": false,
                "revision": 1,
                "state_change_seq": 1,
                "completion_seq": null,
                "issue_key": issue_key,
                "repository": repo,
            })
        })
        .collect();
    Ok(StaticHerdr::from_snapshot(serde_json::from_value(json!({
        "schema_version": 1,
        "herdr_version": "0.9.5",
        "protocol": 22,
        "counters": {"workspaces":9,"tabs":9,"panes":9,"agents":9,"idle":1,"working":4,"blocked":0,"done":0,"unknown":4},
        "agents": agents,
        "active_issue_sessions": ["acme-corp/service#1"]
    }))?))
}

#[test]
fn manual_sessions_above_limits_do_not_block_unrelated_ticket_but_block_same_ticket()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::with_second_issue()?;
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let herdr = manual_herdr_snapshot()?;
    let codexbar = StubCodexbar::codex_eligible();
    let baseline = run_pass_with_planning(
        &h.store,
        ts("2026-12-15T14:00:00Z")?,
        &herdr,
        &[&source],
        &codexbar,
        &dispatcher,
        &h.policies,
    )?;
    let baseline_plan = baseline.plan.ok_or("baseline plan")?;
    assert_eq!(baseline_plan.capacity.active.used, 0);
    assert_eq!(baseline_plan.capacity.manual, 8);
    assert_eq!(baseline_plan.capacity.open.used, 0);
    assert_eq!(
        baseline_plan
            .capacity
            .repositories
            .get(&RepositoryId::parse("acme-corp/service")?)
            .ok_or("service cap")?
            .used,
        0
    );
    assert!(
        !baseline_plan
            .capacity
            .repositories
            .contains_key(&RepositoryId::parse("other-org/other-repo")?)
    );
    assert_eq!(
        baseline_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == "acme-corp/service#1")
            .ok_or("issue 1")?
            .reason,
        Reason::ActiveSession
    );
    assert_eq!(
        baseline_plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == "acme-corp/service#2")
            .ok_or("issue 2")?
            .reason,
        Reason::Selected
    );
    let second_pass = run_pass_with_planning(
        &h.store,
        ts("2026-12-15T14:02:00Z")?,
        &herdr,
        &[&source],
        &codexbar,
        &dispatcher,
        &h.policies,
    )?;
    assert_eq!(second_pass.sent_decisions.len(), 1);
    assert_eq!(dispatcher.calls.get(), 1);
    let second_plan = second_pass.plan.ok_or("second plan")?;
    assert_eq!(second_plan.capacity.active.used, 0);
    assert_eq!(second_plan.capacity.manual, 8);
    Ok(())
}
