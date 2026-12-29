use std::{cell::Cell, rc::Rc};

use agent_supervisor_collect::linear::LinearConfig;
use agent_supervisor_domain::AdapterId;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::{
    LinearAdapterSource, RunPolicies, preview_pass, run_pass_with_planning,
};
use agent_supervisor_store::store::{RunMode, StateStore};

use super::*;
use crate::dispatch::dispatch_support::harness::dispatcher_with;

fn assert_poll_interval_preview_behavior(
    store: &StateStore,
    linear: &LinearAdapterSource<CountingLinearTransport>,
    policies: &RunPolicies,
) -> TestResult {
    let bb_failing_ci = bb_adapter_from("FAILED", "SUCCESSFUL", 1)?;
    let failing_plan = preview_pass(
        store,
        ts("2026-12-16T11:12:00Z")?,
        &EmptyHerdr,
        &[&bb_failing_ci, linear],
        &Quota,
        policies,
    )?
    .plan
    .ok_or("failing preview plan")?;
    assert!(
        failing_plan.items.iter().any(|item| {
            item.candidate.work_id == "pr:bitbucket:acme-corp/service#42"
                && item.reason == Reason::Selected
        }),
        "Bitbucket candidate must remain Selected instead of DEGRADED: {:?}",
        failing_plan.items
    );
    assert!(
        failing_plan
            .items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.candidate.available),
        "Linear ticket must remain present and available in plan: {:?}",
        failing_plan.items
    );
    assert!(
        failing_plan
            .items
            .iter()
            .all(|item| item.reason != Reason::Degraded),
        "no candidate should be DEGRADED on poll_interval skip: {:?}",
        failing_plan.items
    );

    let bb_green = bb_adapter_from("SUCCESSFUL", "SUCCESSFUL", 1)?;
    let preview_herdr = CountingHerdr {
        reads: Cell::new(0),
        appear_active_on_read: None,
    };
    let preview_plan = preview_pass(
        store,
        ts("2026-12-16T11:12:00Z")?,
        &preview_herdr,
        &[&bb_green, linear],
        &Quota,
        policies,
    )?
    .plan
    .ok_or("preview plan")?;
    assert!(preview_herdr.reads.get() >= 2);
    assert!(
        preview_plan
            .items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.reason == Reason::Selected),
        "expected ACME-42 selected in preview plan, got {:?}",
        preview_plan.items
    );

    let active_on_verify_herdr = CountingHerdr {
        reads: Cell::new(0),
        appear_active_on_read: Some(1),
    };
    let blocked_plan = preview_pass(
        store,
        ts("2026-12-16T11:12:00Z")?,
        &active_on_verify_herdr,
        &[&bb_green, linear],
        &Quota,
        policies,
    )?
    .plan
    .ok_or("blocked plan")?;
    assert!(
        blocked_plan
            .items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.reason == Reason::ActiveSession),
        "dispatch verification must still refresh Herdr and block active sessions: {:?}",
        blocked_plan.items
    );
    Ok(())
}

#[test]
fn dispatch_verification_preserves_collected_data_when_adapters_skip_for_poll_interval()
-> TestResult {
    let root = temp_dir("poll-interval-verify")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    let linear_calls = Rc::new(Cell::new(0));
    let linear = LinearAdapterSource::new(
        LinearConfig::new("ACME".to_owned())?,
        CountingLinearTransport {
            body: linear_response_body_with_comments(0),
            calls: Rc::clone(&linear_calls),
        },
    );
    let bb_green = bb_adapter_from("SUCCESSFUL", "SUCCESSFUL", 1)?;

    let baseline = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &EmptyHerdr,
        &[&bb_green, &linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    assert_eq!(linear_calls.get(), 1);

    assert_poll_interval_preview_behavior(&store, &linear, &policies)?;

    let live = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:12:00Z")?,
        &EmptyHerdr,
        &[&bb_green, &linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let live_plan = live.plan.ok_or("live plan")?;
    assert!(
        live_plan
            .items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.reason == Reason::Selected),
        "expected ACME-42 selected in live plan, got {:?}",
        live_plan.items
    );
    assert!(
        live_plan
            .items
            .iter()
            .all(|item| item.reason != Reason::Degraded),
        "Bitbucket candidates must not become DEGRADED in live plan: {:?}",
        live_plan.items
    );
    assert_eq!(live.sent_decisions.len(), 1);
    assert_eq!(
        linear_calls.get(),
        5,
        "each pass after baseline must poll Linear once and skip verification via poll_interval"
    );
    let observations = agent_supervisor_runtime::observations::Observations::load(store.paths())?;
    let observed_linear = observations
        .adapters
        .iter()
        .find(|adapter| adapter.adapter() == AdapterId::Linear)
        .ok_or("observed Linear adapter")?;
    assert_eq!(observed_linear.tickets().len(), 1);
    assert!(observed_linear.partial_errors().is_empty());
    assert!(
        dispatcher
            .commands
            .last_prompt()
            .is_some_and(|prompt| prompt.contains("ACME-42"))
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
