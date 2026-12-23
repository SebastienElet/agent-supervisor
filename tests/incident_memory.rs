mod incidents_support;

use agent_supervisor_runtime::incidents::publish;
use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};
use incidents_support::{MemoryForge, TestResult, observation, setup, time};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn merged_fix_is_persistent_and_the_next_blockage_consults_it() -> TestResult {
    let root = std::env::temp_dir().join(format!("supervisor-fix-memory-{}", std::process::id()));
    fs::create_dir_all(root.join("bin"))?;
    let gh = root.join("bin/gh");
    fs::write(
        &gh,
        "#!/bin/sh\nprintf '%s' '{\"number\":19,\"merged\":true,\"merged_at\":\"2026-01-01T00:01:00Z\",\"merge_commit_sha\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"base\":{\"repo\":{\"full_name\":\"acme-corp/harness\"}}}'\n",
    )?;
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700))?;
    let store = StateStore::new(&root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let (mut incidents, config, policy) = setup()?;
    publish(
        &mut incidents,
        &config,
        &policy,
        &MemoryForge::default(),
        &mut |_| Ok(()),
    )?;
    let id = incidents.incidents.keys().next().ok_or("incident")?.clone();
    let mut state = MachineState::empty(RunMode::Live, time(0)?);
    state.planning_mut().incidents = incidents;
    lock.save_state(&state)?;
    lock.release()?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["incidents", "--state-dir"])
        .arg(&root)
        .args([
            "record-fix",
            &id,
            "acme-corp/harness#19",
            "--regression-test",
            "unacknowledged_start_survives_restart",
            "--scope",
            "harness",
            "--fixed-version",
            "0.4.0",
        ])
        .env("PATH", root.join("bin"))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let state = store.load_state()?.ok_or("state")?;
    let mut incidents = state.planning().incidents.clone();
    let mut obs = observation("next")?;
    obs.task = "acme-corp/service#43".into();
    obs.harness_version = "0.4.0".into();
    incidents.observe(&[obs], &time(2)?)?;
    let serialized = serde_json::to_value(&incidents)?;
    assert_eq!(
        serialized
            .pointer("/fixes")
            .ok_or("missing field")?
            .as_object()
            .ok_or("fixes")?
            .len(),
        1
    );
    let next = serialized
        .pointer("/incidents")
        .ok_or("missing field")?
        .as_object()
        .ok_or("incidents")?
        .values()
        .find(|incident| {
            incident.get("task").and_then(Value::as_str) == Some("acme-corp/service#43")
        })
        .ok_or("next incident")?;
    assert_eq!(
        next.pointer("/history/0/assessment")
            .ok_or("missing field")?,
        &json!("possible_recurrence")
    );
    assert_eq!(
        next.pointer("/history/0/fix/pull_request")
            .ok_or("missing field")?,
        &json!(19)
    );
    assert_eq!(
        next.pointer("/history/0/fix/regression_test")
            .ok_or("missing field")?,
        &json!("unacknowledged_start_survives_restart")
    );
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["incidents", "--state-dir"])
        .arg(&root)
        .arg("list")
        .output()?;
    assert!(output.status.success());
    let listed: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        listed.pointer("/fixes").ok_or("missing field")?,
        serialized.pointer("/fixes").ok_or("missing field")?
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn top_reports_distinct_incidents_time_recurrences_and_version_rates() -> TestResult {
    let root = std::env::temp_dir().join(format!(
        "supervisor-incident-metrics-{}",
        std::process::id()
    ));
    let store = StateStore::new(&root, RunMode::Live);
    let (mut incidents, _, _) = setup()?;
    incidents.observe(&[observation("1")?], &time(1)?)?;
    let mut second = observation("2")?;
    second.task = "acme-corp/service#43".into();
    second.blocked = false;
    incidents.observe(&[second.clone()], &time(1)?)?;
    second.blocked = true;
    incidents.observe(&[observation("1")?, second], &time(2)?)?;
    let mut state = MachineState::empty(RunMode::Live, time(2)?);
    state.planning_mut().incidents = incidents;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(output.status.success());
    let status: Value = serde_json::from_slice(&output.stdout)?;
    let metrics = status
        .pointer("/metrics/incidents")
        .ok_or("missing field")?;
    assert_eq!(
        metrics
            .pointer("/distinct_incidents")
            .ok_or("missing field")?,
        &json!(1)
    );
    assert_eq!(
        metrics.pointer("/occurrences").ok_or("missing field")?,
        &json!(2)
    );
    assert_eq!(
        metrics.pointer("/blocked_seconds").ok_or("missing field")?,
        &json!(120)
    );
    assert_eq!(
        metrics
            .pointer("/post_deployment_recurrences")
            .ok_or("missing field")?,
        &json!(0)
    );
    assert_eq!(
        metrics
            .pointer("/by_version/0.3.0/tasks")
            .ok_or("missing field")?,
        &json!(2)
    );
    assert_eq!(
        metrics
            .pointer("/by_version/0.3.0/incidents_per_100_tasks")
            .ok_or("missing field")?,
        &json!(50.0)
    );
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(output.status.success());
    let frame = String::from_utf8(output.stdout)?;
    assert!(frame.contains("Incidents 1"));
    assert!(frame.contains("Blocked 120s"));
    assert!(frame.contains("Recurrences 0"));
    assert!(frame.contains("0.3.0: 50.00/100 tasks (2 tasks)"));
    fs::remove_dir_all(root)?;
    Ok(())
}
