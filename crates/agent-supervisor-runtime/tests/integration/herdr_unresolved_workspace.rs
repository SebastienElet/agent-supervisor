use std::error::Error;

use agent_supervisor_domain::{HerdrId, PartialError, PartialErrorScope, RepositoryId};
use agent_supervisor_planning::{Reason, wakeup::WakeupPolicy};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_runtime::run::{BlockedScope, execute_run_pass};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, RunMode};

use crate::runtime_support::{
    adapter::{RecordingDispatcher, StaticAdapter, github_adapter},
    codexbar::StubCodexbar,
    herdr::StaticHerdr,
    temp_root::TempRoot,
    ts,
};

mod fixtures;
mod seed;

use fixtures::build_snapshot;
use seed::{open_issue, pass_options, seed_active_w2_work, trusted_policy};

#[test]
fn unresolved_workspace_does_not_trigger_closure_or_dispatch() -> Result<(), Box<dyn Error>> {
    let dir = TempRoot::new("unresolved-ws", "closure-dispatch")?;
    let store = dir.store(RunMode::Live);
    let policy = trusted_policy()?;
    let wakeup_policy = WakeupPolicy::default();
    let repo = RepositoryId::parse("acme-corp/service")?;
    let scope = BlockedScope::from_repositories([repo.clone()]);
    let codexbar = StubCodexbar::codex_eligible();

    let issue_11 = open_issue("I_11", "acme-corp/service#11", "Active work in w1")?;
    let issue_22 = open_issue("I_22", "acme-corp/service#22", "Bound work in w2")?;
    let issue_99 = open_issue("I_99", "acme-corp/service#99", "Unstarted issue")?;
    let tickets = vec![issue_11, issue_22.clone(), issue_99];

    let t0 = ts("2026-12-20T10:00:00Z")?;
    let baseline_adapter = StaticAdapter::ok(github_adapter(
        &t0,
        Vec::new(),
        tickets.clone(),
        Vec::new(),
    )?)
    .with_repositories(vec![repo.clone()]);
    let (healthy_snapshot, healthy_worktrees) = build_snapshot(AgentStatus::Blocked, false)?;
    let healthy_herdr =
        StaticHerdr::from_snapshot(healthy_snapshot).with_worktrees(healthy_worktrees);
    let dispatcher = RecordingDispatcher::accepting();
    let baseline_report = execute_run_pass(
        &store,
        t0,
        &healthy_herdr,
        &[&baseline_adapter],
        &codexbar,
        &dispatcher,
        pass_options(&policy, &wakeup_policy, &scope),
    )?;
    assert_eq!(baseline_report.partial_errors.len(), 0);

    let (blocked_id, finished_id) = seed_active_w2_work(&store, &issue_22)?;

    let t1 = ts("2026-12-20T10:05:00Z")?;
    let degraded_adapter = StaticAdapter::ok(github_adapter(&t1, Vec::new(), tickets, Vec::new())?)
        .with_repositories(vec![repo]);
    let (degraded_snapshot, degraded_worktrees) = build_snapshot(AgentStatus::Done, true)?;
    let degraded_herdr =
        StaticHerdr::from_snapshot(degraded_snapshot).with_worktrees(degraded_worktrees);
    let degraded_dispatcher = RecordingDispatcher::accepting();
    let report = execute_run_pass(
        &store,
        t1,
        &degraded_herdr,
        &[&degraded_adapter],
        &codexbar,
        &degraded_dispatcher,
        pass_options(&policy, &wakeup_policy, &scope),
    )?;

    assert_eq!(report.partial_errors.len(), 1);
    assert_eq!(
        report.partial_errors.first().map(PartialError::scope),
        Some(&PartialErrorScope::HerdrWorkspace {
            workspace_id: HerdrId::parse("w2")?,
        })
    );
    assert!(degraded_dispatcher.batches().is_empty());
    assert!(report.sent_decisions.is_empty());
    assert!(!report.obsoleted_decisions.contains(&blocked_id));
    assert!(!report.obsoleted_decisions.contains(&finished_id));

    let plan = report.plan.as_ref().ok_or("plan")?;
    assert!(
        plan.items
            .iter()
            .all(|item| item.reason != Reason::Selected)
    );
    assert!(plan.items.iter().any(|item| {
        item.candidate.work_id == "acme-corp/service#99" && item.reason == Reason::Degraded
    }));

    let persisted = store.load_state()?.ok_or("persisted state")?;
    assert!(
        persisted
            .planning()
            .executions
            .contains_key("acme-corp/service#22")
    );
    assert_eq!(
        persisted
            .find_decision(&blocked_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    assert_eq!(
        persisted
            .find_decision(&finished_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    Ok(())
}
