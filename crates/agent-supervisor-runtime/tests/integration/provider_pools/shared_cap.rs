use std::{collections::BTreeMap, error::Error};

use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::DisabledWakeupDispatcher;

use crate::runtime_support::herdr::empty_herdr;

use super::{PoolHarness, run_pool_pass, three_repo_adapter};

#[test]
fn simultaneous_qwen_and_gpt_oss_respect_one_shared_cap_while_other_providers_stay_eligible()
-> Result<(), Box<dyn Error>> {
    let harness = PoolHarness::new("shared-cap")?;
    let adapter = three_repo_adapter("2026-12-15T14:00:00Z")?;

    let report = run_pool_pass(
        &harness.store,
        "2026-12-15T14:00:00Z",
        &empty_herdr()?,
        &adapter,
        &harness.policy,
        &DisabledWakeupDispatcher,
    )?;
    let plan = report.plan.ok_or("expected plan")?;
    let by_work: BTreeMap<_, _> = plan
        .items
        .iter()
        .map(|item| (item.candidate.work_id.as_str(), item.reason))
        .collect();
    assert_eq!(by_work.get("acme/qwen-repo#1"), Some(&Reason::Selected));
    assert_eq!(
        by_work.get("acme/oss-repo#2"),
        Some(&Reason::ProviderCapacity)
    );
    assert_eq!(by_work.get("acme/codex-repo#3"), Some(&Reason::Selected));
    Ok(())
}
