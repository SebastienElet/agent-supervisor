use std::error::Error;

use agent_supervisor_domain::{
    AdapterResult, AgentStatus, CircuitStatus, Priority, SafeErrorClass, Timestamp,
};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::{plan::PlanPolicy, run::DisabledWakeupDispatcher};
use agent_supervisor_store::store::{RunLockAcquisition, RunMode, StateStore};

use crate::runtime_support::{adapter::RecordingDispatcher, herdr::empty_herdr, ts};

use super::{
    PoolHarness,
    circuit_probe::{verify_failed_probe_reopens, verify_second_probe_recovers},
    herdr_with_agents, make_adapter, make_agent, make_ticket, run_pool_pass, three_repo_adapter,
};

fn trip_local_circuit(
    store: &StateStore,
    policy: &PlanPolicy,
    tickets_t0: &AdapterResult,
) -> Result<(), Box<dyn Error>> {
    let running_qwen = herdr_with_agents(vec![make_agent(
        "term-qwen",
        "claude",
        AgentStatus::Working,
        "acme/qwen-repo#99",
        "acme/qwen-repo",
    )?])?;
    run_pool_pass(
        store,
        "2026-12-15T14:00:00Z",
        &running_qwen,
        tickets_t0,
        policy,
        &DisabledWakeupDispatcher,
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    let tripped_at = ts("2026-12-15T14:01:00Z")?;
    state.set_updated_at(tripped_at.clone())?;
    let circuit = state
        .planning_mut()
        .provider_circuits
        .entry("local".to_owned())
        .or_default();
    circuit.record_infrastructure_failure(&tripped_at, SafeErrorClass::ProviderOutage, 2, 300)?;
    circuit.record_infrastructure_failure(&tripped_at, SafeErrorClass::Timeout, 2, 300)?;
    lock.save_state(&state)?;
    lock.release()?;

    let tripped = run_pool_pass(
        store,
        "2026-12-15T14:01:00Z",
        &empty_herdr()?,
        tickets_t0,
        policy,
        &DisabledWakeupDispatcher,
    )?;
    assert!(
        tripped
            .plan
            .ok_or("tripped plan")?
            .items
            .iter()
            .any(|item| {
                item.candidate.work_id == "acme/qwen-repo#1"
                    && item.reason == Reason::ProviderOutage
                    && item.next_retry_at.as_ref().map(Timestamp::as_str)
                        == Some("2026-12-15T14:06:00Z")
            })
    );
    Ok(())
}

#[test]
fn fake_clock_replays_outage_restart_cooldown_single_probe_reopen_and_recovery()
-> Result<(), Box<dyn Error>> {
    let harness = PoolHarness::new("circuit-replay")?;
    let tickets_t0 = three_repo_adapter("2026-12-15T14:00:00Z")?;
    trip_local_circuit(&harness.store, &harness.policy, &tickets_t0)?;

    let restarted = StateStore::new(&harness.state_root, RunMode::Live);
    let during = run_pool_pass(
        &restarted,
        "2026-12-15T14:03:00Z",
        &empty_herdr()?,
        &tickets_t0,
        &harness.policy,
        &DisabledWakeupDispatcher,
    )?;
    let during_plan = during.plan.ok_or("during plan")?;
    for work in ["acme/qwen-repo#1", "acme/oss-repo#2"] {
        let item = during_plan
            .items
            .iter()
            .find(|i| i.candidate.work_id == work)
            .ok_or("local item")?;
        assert_eq!(item.reason, Reason::ProviderOutage);
        assert_eq!(
            item.next_retry_at.as_ref().map(Timestamp::as_str),
            Some("2026-12-15T14:06:00Z")
        );
    }
    assert!(
        during_plan.items.iter().any(|i| {
            i.candidate.work_id == "acme/codex-repo#3" && i.reason == Reason::Selected
        })
    );

    let probe1 = RecordingDispatcher::accepting().without_planned_webhook();
    let probe_pass = run_pool_pass(
        &restarted,
        "2026-12-15T14:06:00Z",
        &empty_herdr()?,
        &make_adapter(
            "2026-12-15T14:06:00Z",
            vec![
                make_ticket("acme/qwen-repo", 1, "2026-12-15T13:50:00Z", Priority::P1)?,
                make_ticket("acme/oss-repo", 2, "2026-12-15T13:55:00Z", Priority::P2)?,
            ],
        )?,
        &harness.policy,
        &probe1,
    )?;
    let probe_plan = probe_pass.plan.ok_or("probe plan")?;
    assert_eq!(
        probe_plan
            .items
            .iter()
            .find(|i| i.candidate.work_id == "acme/qwen-repo#1")
            .map(|i| i.reason),
        Some(Reason::Selected)
    );
    assert_eq!(
        probe_plan
            .items
            .iter()
            .find(|i| i.candidate.work_id == "acme/oss-repo#2")
            .map(|i| i.reason),
        Some(Reason::ProviderOutage)
    );
    assert_eq!(probe1.sent_ids().len(), 1);
    let half_open = restarted
        .load_state()?
        .ok_or("state")?
        .planning()
        .provider_circuits
        .get("local")
        .cloned()
        .ok_or("local circuit")?;
    assert_eq!(half_open.status, CircuitStatus::HalfOpen);
    assert_eq!(half_open.probe_work_id.as_deref(), Some("acme/qwen-repo#1"));

    verify_failed_probe_reopens(&restarted, &harness.policy)?;
    verify_second_probe_recovers(&restarted, &harness.policy)
}
