use agent_supervisor_runtime::review::{Outcome, Progress, advance};
use agent_supervisor_store::store::{MachineState, RunMode};

use crate::{
    forge_support::{AgentStub, ForgeStub, Harness, TestResult, target},
    runtime_support::ts,
};

#[test]
fn unavailable_evidence_and_uncertain_writes_never_retry_mutations() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.default_config()?;
    let forge = ForgeStub::new()?;
    let agent = AgentStub::default();
    let mut progress = Progress::default();
    forge.fail_read.set(true);
    assert!(matches!(
        advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut progress,
            &mut |_| Ok(())
        )?,
        Outcome::Human(_)
    ));
    assert!(forge.writes.borrow().is_empty());
    forge.fail_read.set(false);
    forge.fail_write.set(true);
    let mut durable = Progress::default();
    assert!(matches!(
        advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut progress,
            &mut |p| {
                durable = p.clone();
                Ok(())
            }
        )?,
        Outcome::Human(_)
    ));
    assert!(durable.intent.is_some());
    let recovered: Progress = serde_json::from_str(&serde_json::to_string(&durable)?)?;
    progress = recovered;
    assert!(matches!(
        advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut progress,
            &mut |_| Ok(())
        )?,
        Outcome::Human(_)
    ));
    assert_eq!(forge.writes.borrow().len(), 1);
    Ok(())
}

#[test]
fn failed_checkpoint_prevents_external_write() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.default_config()?;
    let forge = ForgeStub::new()?;
    assert!(
        advance(
            &config,
            &target(),
            &forge,
            &AgentStub::default(),
            &mut Progress::default(),
            &mut |_| Err("disk full".into())
        )
        .is_err()
    );
    assert!(forge.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn historical_machine_state_defaults_to_no_forge_progress() -> TestResult {
    let state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    let mut historical = serde_json::to_value(state)?;
    historical
        .get_mut("planning")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("planning")?
        .remove("reviews");
    let decoded: MachineState = serde_json::from_value(historical)?;
    assert!(decoded.planning().reviews.is_empty());
    Ok(())
}
