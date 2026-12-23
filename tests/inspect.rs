use std::{error::Error, fs, path::PathBuf, process::Command};

#[test]
fn views_read_missing_state_without_creating_it() -> Result<(), Box<dyn Error>> {
    let root =
        std::env::temp_dir().join(format!("supervisor-inspect-missing-{}", std::process::id()));
    for (view, flag) in [("status", "--json"), ("top", "--snapshot")] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"));
        command.args([view, "--state-dir"]).arg(&root).env_clear();
        command.arg(flag);
        let output = command.output()?;
        assert!(
            output.status.success(),
            "{view}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if view == "status" {
            let _: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        } else {
            assert!(!output.stdout.is_empty());
        }
        assert!(!root.exists());
    }
    Ok(())
}

fn temporary_root(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    let root =
        std::env::temp_dir().join(format!("supervisor-inspect-{name}-{}", std::process::id()));
    fs::create_dir_all(&root)?;
    Ok(root)
}

#[test]
fn status_and_top_do_not_take_the_run_lock_or_change_existing_state() -> Result<(), Box<dyn Error>>
{
    use agent_supervisor_domain::Timestamp;
    use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};
    let root = temporary_root("locked")?;
    let store = StateStore::new(&root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("test lock busy".into());
    };
    lock.save_state(&MachineState::empty(
        RunMode::Live,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
    ))?;
    let before = fs::read(store.paths().state_file())?;
    let metadata = fs::metadata(store.paths().state_file())?.modified()?;
    for (view, flag) in [("status", "--json"), ("top", "--snapshot")] {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([view, flag, "--state-dir"])
            .arg(&root)
            .env_clear()
            .output()?;
        assert!(output.status.success());
        if view == "top" {
            let text = String::from_utf8(output.stdout)?;
            for panel in ["LIVE", "Work", "Inspector", "p pause"] {
                assert!(text.contains(panel), "missing {panel}: {text}");
            }
        }
        assert_eq!(fs::read(store.paths().state_file())?, before);
        assert_eq!(
            fs::metadata(store.paths().state_file())?.modified()?,
            metadata
        );
    }
    assert!(!root.join("observations.json").exists());
    lock.release()?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn pipeline_correlates_blocked_agents_decisions_observations_and_deliveries()
-> Result<(), Box<dyn Error>> {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect");
    for (view, expected, excluded) in [
        (
            "attention",
            vec![
                "agent-supervisor#42 codex · blocked",
                "BLOCKED 3h12m",
                "Grok Bot · HTTP 202",
                "dotfiles#23 claude · blocked",
                "38m",
                "https://github.com/demo-org/agent-supervisor/issues/42",
                "agent-supervisor#47 · CI failure",
                "DEFER",
                "Supervisor pass · debounce",
            ],
            vec!["dotfiles#43", "CI cancelled"],
        ),
        (
            "observations",
            vec![
                "#43 · CI cancelled",
                "No linked",
                "term_demo3 codex · working",
            ],
            vec!["agent-supervisor#42", "agent-supervisor#47"],
        ),
        (
            "webhooks",
            vec![
                "Grouped wake-up",
                "Grok Bot · HTTP 202",
                "demo-delivery",
                "demo-blocked",
                "codex",
            ],
            vec!["CI cancelled"],
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["top", "--snapshot", "--view", view, "--state-dir"])
            .arg(&fixture)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout)?;
        for value in expected {
            assert!(text.contains(value), "missing {value}: {text}");
        }
        for value in excluded {
            assert!(!text.contains(value), "unexpected {value}: {text}");
        }
    }
    Ok(())
}

#[test]
fn unreadable_blocked_tracking_is_visible_and_read_only() -> Result<(), Box<dyn Error>> {
    let root = temporary_root("bad-blocked")?;
    let file = root.join("blocked.json");
    fs::write(&file, b"invalid")?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("Blocked tracking unavailable"));
    assert_eq!(fs::read(&file)?, b"invalid");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn work_source_decisions_are_observations_in_the_pipeline() -> Result<(), Box<dyn Error>> {
    let root = temporary_root("work-observation")?;
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect/state.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(fixture)?)?;
    let decisions = state
        .get_mut("decisions")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("decisions")?;
    let mut decision = decisions.get(1).ok_or("pending decision")?.clone();
    *decision.get_mut("id").ok_or("decision id")? = serde_json::json!("work-ci");
    *decision.get_mut("event_ids").ok_or("decision events")? =
        serde_json::json!(["bitbucket:demo-team/backend#18:ci=check-18:attempt=1:failure"]);
    decisions.push(decision);
    fs::write(root.join("state.json"), serde_json::to_vec(&state)?)?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--view", "observations", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(output.status.success());
    let frame = String::from_utf8(output.stdout)?;
    assert!(frame.contains("bitbucket:demo-team/backend#18"));
    assert!(frame.contains("Work source · no wake-up"));
    assert!(frame.contains("https://bitbucket.org/demo-team/backend/pull-requests/18"));
    assert!(!frame.contains("PR #47 · CI failure"));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn human_readable_status_digest_works_without_json_and_never_takes_run_lock()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::Timestamp;
    use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};

    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect");
    let human_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--state-dir",
            fixture.to_str().ok_or("fixture path")?,
            "--at",
            "2026-12-01T10:12:30Z",
        ])
        .env_clear()
        .output()?;
    assert!(
        human_out.status.success(),
        "{}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let digest = String::from_utf8(human_out.stdout)?;
    for expected in [
        "AGENT SUPERVISOR [LIVE]",
        "Capacity",
        "Alerts",
        "Activity",
        "PRIO",
        "STATE",
        "WORK",
        "AGENT",
        "AGE",
        "NEXT / BLOCKER",
        "demo-org/agent-supervisor#42",
        "3h12m",
        "Events",
        "Passes",
        "Decisions",
        "Webhooks",
    ] {
        assert!(digest.contains(expected), "missing {expected}:\n{digest}");
    }

    let json_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--json",
            "--state-dir",
            fixture.to_str().ok_or("fixture path")?,
            "--at",
            "2026-12-01T10:12:30Z",
        ])
        .env_clear()
        .output()?;
    assert!(json_out.status.success());
    let json_value: serde_json::Value = serde_json::from_slice(&json_out.stdout)?;
    assert_eq!(json_value.get("mode"), Some(&serde_json::json!("live")));
    assert!(json_value.get("decisions").is_some());
    assert!(json_value.get("capacity").is_some());
    assert!(json_value.get("metrics").is_some());

    let root = temporary_root("status-digest-locked")?;
    let store = StateStore::new(&root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("test lock busy".into());
    };
    lock.save_state(&MachineState::empty(
        RunMode::Live,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
    ))?;
    let before = fs::read(store.paths().state_file())?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout)?;
    assert!(text.contains("AGENT SUPERVISOR [LIVE]"), "{text}");
    assert_eq!(fs::read(store.paths().state_file())?, before);
    lock.release()?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn top_and_status_recover_cleanly_from_legacy_pr_fixes_state_without_mutating_files()
-> Result<(), Box<dyn Error>> {
    let root = temporary_root("legacy-pr-fixes-upgrade")?;
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/agent-supervisor-store/tests/fixtures/state_v0_4_1_pr_fixes.json");
    let state_bytes = fs::read(&fixture)?;
    fs::write(root.join("state.json"), &state_bytes)?;

    let legacy_observations = serde_json::json!({
        "passes": [
            {
                "at": "2026-12-15T14:00:00Z",
                "outcome": "evaluated",
                "errors": [],
                "failed_wakeup": false,
                "counters": null,
                "deferred_by": null
            }
        ],
        "state_updated_at": "2026-12-15T14:00:00Z",
        "queue": [],
        "sources": {},
        "plan": {
            "items": [],
            "capacity": {
                "active": {"used": 0, "limit": 3},
                "open": {"used": 0, "limit": 6},
                "wakeups": {"used": 0, "limit": 4},
                "repositories": {}
            },
            "input": {
                "snapshot": {
                    "candidates": [],
                    "workload": [],
                    "quota_used_percent": 15.0
                },
                "policy": {},
                "state": {
                    "pr_fixes": {}
                },
                "evaluated_at": "2026-12-15T14:00:00Z"
            }
        }
    });
    let obs_bytes = serde_json::to_vec_pretty(&legacy_observations)?;
    fs::write(root.join("observations.json"), &obs_bytes)?;

    let top_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "top",
            "--snapshot",
            "--state-dir",
            root.to_str().ok_or("root path")?,
            "--at",
            "2026-12-15T14:01:00Z",
        ])
        .env_clear()
        .output()?;
    assert!(
        top_out.status.success(),
        "top --snapshot failed: {}",
        String::from_utf8_lossy(&top_out.stderr)
    );
    let top_text = String::from_utf8(top_out.stdout)?;
    assert!(!top_text.contains("State unavailable"), "{top_text}");
    assert!(top_text.contains("LIVE"), "{top_text}");

    let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--json",
            "--state-dir",
            root.to_str().ok_or("root path")?,
            "--at",
            "2026-12-15T14:01:00Z",
        ])
        .env_clear()
        .output()?;
    assert!(
        status_out.status.success(),
        "status --json failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout)?;
    assert_eq!(
        status_json.get("initialized"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        status_json.get("planning_inputs_available"),
        Some(&serde_json::json!(true))
    );

    assert_eq!(fs::read(root.join("state.json"))?, state_bytes);
    assert_eq!(fs::read(root.join("observations.json"))?, obs_bytes);
    fs::remove_dir_all(root)?;
    Ok(())
}
