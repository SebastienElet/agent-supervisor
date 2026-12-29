use std::{cell::Cell, error::Error};

use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::WakeupOutcome;
use agent_supervisor_store::{
    planning::PlanState,
    store::{MachineState, RunLockAcquisition},
};
use serde_json::{Value, json};

use crate::runtime_support::ts;

use super::{Dispatcher, Harness, Source};

#[test]
fn native_dependencies_re_evaluate_on_the_next_pass() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    source.edit(
        "labels",
        json!({"nodes":[{"name":"urgent"}],"pageInfo":{"hasNextPage":false}}),
    )?;
    source.edit("blockedBy",json!({"nodes":[{"number":2,"state":"OPEN","stateReason":null,"repository":{"nameWithOwner":"acme-corp/service"}}],"pageInfo":{"hasNextPage":false}}))?;
    let baseline = h.pass(0, &source, &dispatcher)?;
    assert!(
        baseline
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::WaitDependency)
    );
    h.pass(2, &source, &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 0);
    source.edit("blockedBy",json!({"nodes":[{"number":2,"state":"CLOSED","stateReason":"NOT_PLANNED","repository":{"nameWithOwner":"acme-corp/service"}}],"pageInfo":{"hasNextPage":false}}))?;
    assert!(
        h.pass(4, &source, &dispatcher)?
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::DependencyConfirmation)
    );
    source.edit("blockedBy",json!({"nodes":[{"number":2,"state":"CLOSED","stateReason":"COMPLETED","repository":{"nameWithOwner":"acme-corp/service"}}],"pageInfo":{"hasNextPage":false}}))?;
    assert_eq!(h.pass(6, &source, &dispatcher)?.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn open_github_blocker_unblocks_as_soon_as_its_pr_merges_into_integration_branch()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let set_blocker_prs = |prs: Value| -> Result<(), Box<dyn Error>> {
        source.edit(
            "blockedBy",
            json!({
                "nodes": [{
                    "number": 2,
                    "state": "OPEN",
                    "stateReason": null,
                    "repository": {
                        "nameWithOwner": "acme-corp/service",
                        "defaultBranchRef": { "name": "main" }
                    },
                    "closedByPullRequestsReferences": {
                        "pageInfo": { "hasNextPage": false },
                        "nodes": prs
                    }
                }],
                "pageInfo": { "hasNextPage": false }
            }),
        )
    };

    set_blocker_prs(json!([{"state": "MERGED", "baseRefName": "feature/staging"}]))?;
    let baseline = h.pass(0, &source, &dispatcher)?;
    let plan = baseline.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert_eq!(plan.capacity.open.used, 0);
    assert!(plan.items.iter().all(|item| {
        item.reason == Reason::WaitDependency
            && item.explanation.contains("acme-corp/service#2")
            && item.explanation.contains("WAIT_DEPENDENCY")
    }));

    h.pass(2, &source, &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 0);

    set_blocker_prs(json!([{"state": "MERGED", "baseRefName": "main"}]))?;
    let unblocked = h.pass(4, &source, &dispatcher)?;
    assert_eq!(unblocked.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn local_planning_fields_publish_together_and_legacy_state_is_readable()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Skipped),
    };
    h.pass(0, &Source::new(), &dispatcher)?;
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let initial = lock.load_state()?.ok_or("state")?;
    let mut next = initial.clone();
    let until = ts("2026-12-15T15:00:00Z")?;
    next.planning_mut()
        .cooldowns
        .insert("acme-corp/service#1".into(), until.clone());
    next.planning_mut()
        .retry_after
        .insert("acme-corp/service#1".into(), until);
    next.planning_mut()
        .paused_repositories
        .insert(RepositoryId::parse("acme-corp/service")?);
    next.planning_mut().handled_events.insert("event-1".into());
    let staged = lock.stage_state(&next)?;
    assert_eq!(h.store.load_state()?, Some(initial.clone()));
    staged.abort()?;
    assert_eq!(h.store.load_state()?, Some(initial));
    lock.save_state(&next)?;
    assert_eq!(h.store.load_state()?, Some(next.clone()));
    let mut legacy = serde_json::to_value(next)?;
    legacy.as_object_mut().ok_or("object")?.remove("planning");
    let decoded: MachineState = serde_json::from_value(legacy)?;
    assert_eq!(decoded.planning(), &PlanState::default());
    Ok(())
}
