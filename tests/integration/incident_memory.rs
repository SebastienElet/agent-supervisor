use crate::incidents_support;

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
            .pointer("/unobserved_gap_seconds")
            .ok_or("missing field")?,
        &json!(0)
    );
    assert_eq!(
        metrics.pointer("/unobserved_gaps").ok_or("missing field")?,
        &json!(0)
    );
    assert_eq!(
        metrics.pointer("/elapsed_seconds").ok_or("missing field")?,
        &json!(120)
    );
    assert_eq!(
        metrics
            .pointer("/time_definition/basis")
            .ok_or("missing field")?,
        &json!("observed_blocked_time")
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
    assert!(frame.contains("INC 1 (2m obs)"), "{frame}");
    assert!(!frame.contains("Blocked 120s"), "{frame}");
    assert!(!frame.contains("Recurrences 0"), "{frame}");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn top_status_and_json_distinguish_observed_blocked_time_from_unobserved_gaps() -> TestResult {
    let root =
        std::env::temp_dir().join(format!("supervisor-incident-gap-ui-{}", std::process::id()));
    let store = StateStore::new(&root, RunMode::Live);
    let mut incidents = agent_supervisor_store::incidents::IncidentState::default();
    let obs = observation("1")?;
    let t0 = agent_supervisor_domain::Timestamp::parse("2026-01-01T10:00:00Z")?;
    let t1 = agent_supervisor_domain::Timestamp::parse("2026-01-01T10:02:00Z")?;
    let t_gap = agent_supervisor_domain::Timestamp::parse("2026-01-01T12:02:00Z")?;
    incidents.observe(std::slice::from_ref(&obs), &t0)?;
    incidents.observe(std::slice::from_ref(&obs), &t1)?;
    incidents.observe(&[obs], &t_gap)?;
    let mut state = MachineState::empty(RunMode::Live, t_gap);
    state.planning_mut().incidents = incidents;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let status_json = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(status_json.status.success());
    let status: Value = serde_json::from_slice(&status_json.stdout)?;
    let metrics = status
        .pointer("/metrics/incidents")
        .ok_or("missing incident metrics")?;
    assert_eq!(metrics.pointer("/blocked_seconds"), Some(&json!(120)));
    assert_eq!(
        metrics.pointer("/unobserved_gap_seconds"),
        Some(&json!(7200))
    );
    assert_eq!(metrics.pointer("/unobserved_gaps"), Some(&json!(1)));
    assert_eq!(metrics.pointer("/elapsed_seconds"), Some(&json!(7320)));
    assert_eq!(
        metrics.pointer("/time_definition/basis"),
        Some(&json!("observed_blocked_time"))
    );
    assert_eq!(
        metrics.pointer("/time_definition/max_observation_gap_seconds"),
        Some(&json!(600))
    );

    let status_text = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(status_text.status.success());
    let digest = String::from_utf8(status_text.stdout)?;
    assert!(
        digest.contains("1 incident(s) (2m obs blocked, 2h unobserved gap)"),
        "{digest}"
    );

    let top_attention = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--view", "attention", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(top_attention.status.success());
    let attention = String::from_utf8(top_attention.stdout)?;
    assert!(attention.contains("INC 1 (2m obs + 2h gap)"), "{attention}");
    assert!(
        attention.contains("Observed  120s blocked (confirmed polls <= 600s)"),
        "{attention}"
    );
    assert!(
        attention.contains("Gap       7200s unobserved (1 gap(s))"),
        "{attention}"
    );
    assert!(attention.contains("Elapsed   7320s"), "{attention}");

    let top_metrics = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--view", "metrics", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(top_metrics.status.success());
    let metrics_frame = String::from_utf8(top_metrics.stdout)?;
    assert!(metrics_frame.contains("obs_blocked=2m"), "{metrics_frame}");
    assert!(
        metrics_frame.contains("unobserved_gap=2h (1g)"),
        "{metrics_frame}"
    );
    assert!(metrics_frame.contains("elapsed=2h02m"), "{metrics_frame}");
    assert!(
        metrics_frame.contains("observed_blocked_time"),
        "{metrics_frame}"
    );

    fs::remove_dir_all(root)?;
    Ok(())
}

fn write_multi_build_state(root: &std::path::Path) -> TestResult {
    fs::create_dir_all(root)?;
    let store = StateStore::new(root, RunMode::Live);
    let mut incidents = agent_supervisor_store::incidents::IncidentState::default();
    for (minute, task, build_id) in [
        (0, "acme-corp/service#42", Some("e077986")),
        (1, "acme-corp/service#43", Some("2cda288")),
        (2, "acme-corp/service#44", None),
    ] {
        let mut obs = observation(&minute.to_string())?;
        obs.task = task.into();
        obs.harness_version = "0.5.0".into();
        obs.harness_build_id = build_id.map(str::to_owned);
        incidents.observe(&[obs], &time(minute)?)?;
    }
    let mut state = MachineState::empty(RunMode::Live, time(2)?);
    state.planning_mut().incidents = incidents;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

#[test]
fn local_diagnostics_distinguish_same_version_builds_and_unknown_without_git_checkout() -> TestResult
{
    let root =
        std::env::temp_dir().join(format!("supervisor-incident-builds-{}", std::process::id()));
    write_multi_build_state(&root)?;

    let run_cli = |args: &[&str]| -> Result<std::process::Output, Box<dyn std::error::Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .current_dir(&root)
            .env_clear()
            .args(args)
            .arg("--state-dir")
            .arg(&root)
            .output()?)
    };

    let status_json = run_cli(&["status", "--json"])?;
    assert!(status_json.status.success());
    let status: Value = serde_json::from_slice(&status_json.stdout)?;
    assert_eq!(
        status.pointer("/build/version").and_then(Value::as_str),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert!(status.pointer("/build/build_id").is_some());
    assert_eq!(
        status.pointer("/metrics/incidents/by_version/0.5.0/occurrences"),
        Some(&json!(3))
    );
    let by_build = status
        .pointer("/metrics/incidents/by_build")
        .and_then(Value::as_array)
        .ok_or("missing by_build")?;
    assert_eq!(by_build.len(), 3);
    for expected in [json!("e077986"), json!("2cda288"), Value::Null] {
        assert!(by_build.iter().any(|entry| {
            entry.get("version") == Some(&json!("0.5.0"))
                && entry.get("build_id") == Some(&expected)
                && entry.get("occurrences") == Some(&json!(1))
        }));
    }

    let status_text = run_cli(&["status"])?;
    assert!(status_text.status.success());
    let digest = String::from_utf8(status_text.stdout)?;
    for token in [
        "Build      ",
        "0.5.0+e077986:",
        "0.5.0+2cda288:",
        "0.5.0+unknown:",
    ] {
        assert!(digest.contains(token), "missing {token}:\n{digest}");
    }

    let list = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .current_dir(&root)
        .env_clear()
        .args(["incidents", "--state-dir"])
        .arg(&root)
        .arg("list")
        .output()?;
    assert!(list.status.success());
    let listed: Value = serde_json::from_slice(&list.stdout)?;
    let listed_incidents = listed
        .pointer("/incidents")
        .and_then(Value::as_object)
        .ok_or("incidents map")?;
    for expected in [json!("e077986"), json!("2cda288"), Value::Null] {
        assert!(
            listed_incidents
                .values()
                .any(|item| item.get("harness_build_id") == Some(&expected))
        );
    }

    let top_metrics = run_cli(&["top", "--snapshot", "--view", "metrics"])?;
    assert!(top_metrics.status.success());
    let frame = String::from_utf8(top_metrics.stdout)?;
    for token in ["0.5.0+e077986", "0.5.0+2cda288", "0.5.0+unknown"] {
        assert!(frame.contains(token), "missing {token}:\n{frame}");
    }

    let top_attention = run_cli(&["top", "--snapshot", "--view", "attention"])?;
    assert!(top_attention.status.success());
    let attention_frame = String::from_utf8(top_attention.stdout)?;
    assert!(attention_frame.contains("Build"), "{attention_frame}");

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn status_hides_resolved_incidents_and_bounds_many_historical_builds() -> TestResult {
    let root = std::env::temp_dir().join(format!(
        "supervisor-incident-bounded-{}",
        std::process::id()
    ));
    fs::create_dir_all(&root)?;
    let store = StateStore::new(&root, RunMode::Live);

    let mut resolved_only = agent_supervisor_store::incidents::IncidentState::default();
    let mut obs = observation("resolved-1")?;
    obs.harness_version = "0.5.0".into();
    obs.harness_build_id = Some("aaaa111".into());
    resolved_only.observe(std::slice::from_ref(&obs), &time(0)?)?;
    obs.blocked = false;
    resolved_only.observe(&[obs], &time(1)?)?;
    for idx in 0..50u32 {
        resolved_only.record_task_for_build(
            &format!("acme-corp/service#{idx}"),
            "0.5.0",
            Some(&format!("b{idx:06x}")),
        );
    }
    let mut state = MachineState::empty(RunMode::Live, time(1)?);
    state.planning_mut().incidents = resolved_only;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(status_out.status.success());
    let digest = String::from_utf8(status_out.stdout)?;
    assert!(
        digest.contains("Alerts     none"),
        "resolved incidents should not trigger Alerts:\n{digest}"
    );
    assert!(
        !digest.contains("Incidents  "),
        "resolved incidents should not render historical Incidents build dump:\n{digest}"
    );

    let mut many_builds = agent_supervisor_store::incidents::IncidentState::default();
    for idx in 0..50u32 {
        many_builds.record_task_for_build(
            &format!("acme-corp/clean#{idx}"),
            "0.5.0",
            Some(&format!("c{idx:06x}")),
        );
    }
    for idx in 0..5u8 {
        let mut active = observation(&format!("active-{idx}"))?;
        active.task = format!("acme-corp/service#{}", 100 + u32::from(idx));
        active.harness_version = "0.5.0".into();
        active.harness_build_id = Some(format!("a{idx:06x}"));
        many_builds.observe(&[active], &time(2 + idx)?)?;
    }
    let mut state = MachineState::empty(RunMode::Live, time(10)?);
    state.planning_mut().incidents = many_builds;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(status_out.status.success());
    let digest = String::from_utf8(status_out.stdout)?;
    let incidents_line = digest
        .lines()
        .find(|line| line.starts_with("Incidents  "))
        .ok_or("missing Incidents line")?;
    assert!(
        !incidents_line.contains("0.5.0+c000000"),
        "zero-incident historical builds leaked into Incidents line:\n{incidents_line}"
    );
    assert!(
        incidents_line.contains("+2 more build(s)"),
        "expected bounded summary for remaining active builds:\n{incidents_line}"
    );
    assert!(
        incidents_line.len() < 220,
        "Incidents line is still too long ({} chars):\n{incidents_line}",
        incidents_line.len()
    );

    fs::remove_dir_all(root)?;
    Ok(())
}
