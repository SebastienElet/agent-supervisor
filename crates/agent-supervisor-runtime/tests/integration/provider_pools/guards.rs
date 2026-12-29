use std::{collections::BTreeMap, error::Error};

use agent_supervisor_domain::{
    AdapterResult, CiConclusion, CiStatus, Priority, ProviderPoolPolicy, ProviderPoolQuota,
};
use agent_supervisor_planning::{Reason, RepositoryPolicy};
use agent_supervisor_runtime::{plan::PlanPolicy, run::DisabledWakeupDispatcher};
use agent_supervisor_store::store::StateStore;

use crate::runtime_support::{
    adapter::{RecordingDispatcher, github_adapter},
    fixtures::{PrBuilder, ci_run},
    herdr::empty_herdr,
    ts,
};

use super::{PoolHarness, make_adapter, make_ticket, run_pool_pass};

#[test]
fn observe_policy_and_measured_quota_guards_remain_enforced() -> Result<(), Box<dyn Error>> {
    let harness = PoolHarness::new("observe-and-quota")?;
    let adapter = make_adapter(
        "2026-12-15T14:00:00Z",
        vec![make_ticket(
            "acme/qwen-repo",
            1,
            "2026-12-15T13:50:00Z",
            Priority::P1,
        )?],
    )?;
    run_pool_pass(
        &harness.store,
        "2026-12-15T14:00:00Z",
        &empty_herdr()?,
        &adapter,
        &harness.policy,
        &DisabledWakeupDispatcher,
    )?;
    assert_observe_and_measured_quota_guards(&harness.store, &adapter, harness.policy)
}

fn assert_observe_and_measured_quota_guards(
    store: &StateStore,
    adapter: &AdapterResult,
    mut observe_policy: PlanPolicy,
) -> Result<(), Box<dyn Error>> {
    for rule in observe_policy.repositories.values_mut() {
        rule.policy = RepositoryPolicy::Observe;
    }
    let observe_dispatcher = RecordingDispatcher::accepting().without_planned_webhook();
    let observe_pass = run_pool_pass(
        store,
        "2026-12-15T14:03:00Z",
        &empty_herdr()?,
        adapter,
        &observe_policy,
        &observe_dispatcher,
    )?;
    assert!(observe_dispatcher.sent_ids().is_empty());
    assert!(
        observe_pass
            .plan
            .ok_or("observe plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::Observe)
    );

    let mut no_opt_in = PlanPolicy {
        provider_pools: BTreeMap::from([(
            "local".to_owned(),
            ProviderPoolPolicy {
                active_agents: Some(1),
                failure_threshold: None,
                cooldown_secs: None,
                quota: ProviderPoolQuota::Measured,
            },
        )]),
        ..observe_policy
    };
    for rule in no_opt_in.repositories.values_mut() {
        rule.policy = RepositoryPolicy::Trusted;
    }
    let unknown_quota = run_pool_pass(
        store,
        "2026-12-15T14:04:00Z",
        &empty_herdr()?,
        adapter,
        &no_opt_in,
        &DisabledWakeupDispatcher,
    )?;
    assert!(
        unknown_quota
            .plan
            .ok_or("unknown quota plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::QuotaUnknown)
    );
    Ok(())
}

#[test]
fn ci_failures_never_trip_provider_circuits() -> Result<(), Box<dyn Error>> {
    let harness = PoolHarness::new("ci-no-trip")?;
    let at = ts("2026-12-15T14:00:00Z")?;
    let pr = PrBuilder::open(7, 'a', at.clone())
        .repository("acme/qwen-repo")
        .title("Fix feature")
        .author("work-bot")
        .ci(ci_run(
            "ci-1",
            "rust",
            1,
            CiStatus::Completed,
            Some(CiConclusion::Failure),
            Some(at.clone()),
        )?)
        .build()?;
    let adapter = github_adapter(
        &at,
        vec![pr],
        vec![make_ticket(
            "acme/qwen-repo",
            1,
            "2026-12-15T13:50:00Z",
            Priority::P1,
        )?],
        Vec::new(),
    )?;

    run_pool_pass(
        &harness.store,
        "2026-12-15T14:00:00Z",
        &empty_herdr()?,
        &adapter,
        &harness.policy,
        &DisabledWakeupDispatcher,
    )?;
    let second = run_pool_pass(
        &harness.store,
        "2026-12-15T14:02:00Z",
        &empty_herdr()?,
        &adapter,
        &harness.policy,
        &DisabledWakeupDispatcher,
    )?;
    let persisted = harness.store.load_state()?.ok_or("state")?;
    assert!(persisted.planning().provider_circuits.is_empty());
    assert!(second.plan.ok_or("plan")?.items.iter().any(|item| {
        item.candidate.work_id == "acme/qwen-repo#1" && item.reason == Reason::Selected
    }));
    Ok(())
}
