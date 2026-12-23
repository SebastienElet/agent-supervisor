mod incidents_support;
use agent_supervisor_runtime::incidents::publish;
use agent_supervisor_store::incidents::{Evidence, Publication};
use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};
use incidents_support::{MemoryForge, TestResult, setup, time};
use std::{fs, process::Command};

#[test]
fn runtime_state_survives_cut_and_cli_exposes_arbitration_and_qualification() -> TestResult {
    let root = std::env::temp_dir().join(format!(
        "supervisor-incident-runtime-{}",
        std::process::id()
    ));
    fs::create_dir_all(&root)?;
    let store = StateStore::new(&root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let (mut incidents, config, policy) = setup()?;
    let id = incidents.incidents.keys().next().ok_or("incident")?.clone();
    incidents.qualify(&id, Evidence::Unknown)?;
    let mut state = MachineState::empty(RunMode::Live, time(0)?);
    state.planning_mut().incidents = incidents;
    lock.save_state(&state)?;
    lock.release()?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(output.status.success());
    let frame = String::from_utf8(output.stdout)?;
    assert!(frame.contains("ARBITRATION"));
    assert!(frame.contains("Incident"));
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["incidents", "--state-dir"])
        .arg(&root)
        .args(["qualify", &id, "start-unverified"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .planning()
            .incidents
            .incidents
            .get(&id)
            .ok_or("incident")?
            .publication,
        Publication::Local
    );
    let mut incidents = state.planning().incidents.clone();
    let forge = MemoryForge::default();
    forge.cut.set(true);
    assert!(
        publish(&mut incidents, &config, &policy, &forge, &mut |incidents| {
            state.planning_mut().incidents = incidents.clone();
            lock.save_state(&state).map_err(|error| error.to_string())
        })
        .is_err()
    );
    lock.release()?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    let mut incidents = state.planning().incidents.clone();
    forge.cut.set(false);
    publish(&mut incidents, &config, &policy, &forge, &mut |incidents| {
        state.planning_mut().incidents = incidents.clone();
        lock.save_state(&state).map_err(|error| error.to_string())
    })?;
    assert_eq!(forge.writes.borrow().len(), 1);
    assert!(
        lock.load_state()?
            .ok_or("state")?
            .planning()
            .incidents
            .intents
            .values()
            .all(|intent| intent.result.is_some())
    );
    lock.release()?;
    fs::remove_dir_all(root)?;
    Ok(())
}
