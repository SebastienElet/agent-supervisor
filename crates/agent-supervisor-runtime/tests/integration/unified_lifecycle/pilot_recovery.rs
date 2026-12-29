use std::collections::BTreeMap;

use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    AgentStatus, CoordinatorId, HerdrId,
    lifecycle::{IntentionKind, ObservedSession, ProbeOutcome, WorkItemCommand},
};
use agent_supervisor_runtime::lifecycle::{
    CheckoutInspection, ExternalProbeResult, GithubLifecycleRuntime,
};
use agent_supervisor_store::{
    lifecycle::IntentionTarget,
    store::{MachineState, RunMode},
};

use super::{
    MapCheckoutInspector, REPO, RecordingDispatcher, RecordingPort, StaticAdapter, StaticHerdr,
    TestResult, acquire_lock, github_issues_adapter, live_store,
    pilot_fixtures::{
        degraded_github_adapter, herdr_with_single_agent, herdr_with_unresolved_workspace,
        policy_with_mode, run_lifecycle_pass,
    },
    temp_root, ts, work_item,
};

#[test]
fn pilot_suspends_on_unknown_observations_with_zero_external_effects() -> TestResult {
    let dir = temp_root("pilot-unknown")?;
    let store = live_store(&dir);
    let policy = policy_with_mode(REPO, GithubLifecycleMode::Pilot)?;
    let legacy_dispatcher = RecordingDispatcher::accepting();
    let port = RecordingPort::default();
    let inspector = MapCheckoutInspector {
        inspections: BTreeMap::new(),
        default: CheckoutInspection::Unavailable {
            detail: "git unavailable".to_owned(),
        },
    };
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        ..GithubLifecycleRuntime::default()
    };

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let gh = StaticAdapter::ok(degraded_github_adapter(REPO, &[42], t0.clone())?);
    let herdr = StaticHerdr::from_snapshot(herdr_with_unresolved_workspace()?);
    let report = run_lifecycle_pass(
        &store,
        t0,
        &herdr,
        &gh,
        &legacy_dispatcher,
        &runtime,
        &policy,
        None,
    )
    .result?;

    let pilot = report.github_lifecycle_pilot.as_ref().ok_or("pilot")?;
    assert_eq!(pilot.external_effects_attempted, 0);
    assert!(pilot.outcomes.iter().all(|o| {
        matches!(o.command, Some(WorkItemCommand::Suspend { .. })) && !o.external_effect_attempted
    }));
    assert!(port.launch_calls.borrow().is_empty());
    assert!(port.cleanup_calls.borrow().is_empty());
    assert!(legacy_dispatcher.batches().is_empty());
    Ok(())
}

#[test]
fn pilot_recovers_crashed_dispatched_intention_idempotently_without_duplicate_launch() -> TestResult
{
    let dir = temp_root("pilot-crash-restart")?;
    let store = live_store(&dir);
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:01:00Z")?;
    let id42 = work_item(REPO, "42", 1)?;

    let lock = acquire_lock(&store)?;
    let mut crashed = MachineState::empty(RunMode::Live, t0.clone());
    crashed
        .lifecycles_mut()
        .entry_or_create(id42.clone(), t0.clone());
    let intention = crashed.lifecycles_mut().register_pending_intention(
        &id42,
        IntentionKind::StartSession,
        CoordinatorId::parse("supervisor-live")?,
        IntentionTarget {
            branch: Some("issue-42-workflow".to_owned()),
            ..IntentionTarget::default()
        },
        t0.clone(),
        300,
    )?;
    crashed.lifecycles_mut().mark_intention_dispatched(
        &id42,
        intention.fencing_token(),
        None,
        t0,
    )?;
    lock.save_state(&crashed)?;
    lock.release()?;

    let policy = policy_with_mode(REPO, GithubLifecycleMode::Pilot)?;
    let legacy_dispatcher = RecordingDispatcher::accepting();
    let port = RecordingPort::default();
    port.probe_results
        .borrow_mut()
        .push_back(ExternalProbeResult {
            outcome: ProbeOutcome::EffectObserved,
            observed_session: Some(ObservedSession::Live {
                terminal_id: HerdrId::parse("term-42")?,
                session_id: None,
                status: AgentStatus::Working,
                completion_seq: Some(0),
            }),
            observed_pr: None,
        });
    let inspector = MapCheckoutInspector::absent();
    let runtime = GithubLifecycleRuntime {
        checkout_inspector: Some(&inspector),
        execution_port: Some(&port),
        ..GithubLifecycleRuntime::default()
    };
    let gh = StaticAdapter::ok(github_issues_adapter(REPO, &[42], t1.clone())?);
    let herdr = StaticHerdr::from_snapshot(herdr_with_single_agent(
        "term-42",
        REPO,
        42,
        "working",
        Some(0),
    )?);
    let report = run_lifecycle_pass(
        &store,
        t1,
        &herdr,
        &gh,
        &legacy_dispatcher,
        &runtime,
        &policy,
        None,
    )
    .result?;

    let pilot = report.github_lifecycle_pilot.as_ref().ok_or("pilot")?;
    assert_eq!(pilot.external_effects_attempted, 0);
    assert_eq!(port.probe_calls.borrow().len(), 1);
    assert!(port.launch_calls.borrow().is_empty());
    assert!(legacy_dispatcher.batches().is_empty());
    Ok(())
}
