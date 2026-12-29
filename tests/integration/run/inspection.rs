use std::{error::Error, fs};

use agent_supervisor_domain::{AdapterId, NonEmptyText};
use agent_supervisor_runtime::run::RunStatus;
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunLockAcquisition, RunMode, StateStore,
};
use serde_json::{Value, json};

use crate::{
    cli_support::{assert_success_json, bin_command},
    fakes::{RecordingDispatcher, StaticHerdr, StubAdapter, StubCodexbar, ts},
    scheduling::run_pass,
    temp::TempDir,
};

#[test]
fn legacy_handled_files_on_disk_are_ignored_and_pass_observations_stay_intact()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("run-legacy-handled-on-disk")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    store.ensure_layout()?;
    let now = ts("2026-12-15T14:00:00Z")?;
    let id = DecisionId::parse("legacy")?;
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("pr_comment")?,
        vec![serde_json::from_value(json!(
            "github:acme-corp/service#42:comment=comment-1"
        ))?],
        NonEmptyText::parse("Review comment")?,
        now,
    )?)?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("test lock busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let handled_dir = tmp.join("handled");
    fs::create_dir_all(&handled_dir)?;
    let legacy_file = handled_dir.join(id.as_str());
    let record = json!({"decision_id":"legacy","handled_at":"2026-12-15T14:00:00Z"}).to_string();
    fs::write(&legacy_file, &record)?;

    let before = store.load_state()?.ok_or("state before")?;
    let output = bin_command()
        .args([
            "status",
            "--json",
            "--at",
            "2026-12-15T14:01:00Z",
            "--state-dir",
        ])
        .arg(tmp.path())
        .env_clear()
        .output()?;
    let status: Value = assert_success_json(&output, "status")?;
    assert_eq!(
        status.pointer("/counters/decisions/pending"),
        Some(&json!(1))
    );
    assert_eq!(
        status.pointer("/counters/decisions/handled"),
        Some(&json!(0))
    );
    let log = bin_command()
        .args([
            "top",
            "--snapshot",
            "--view",
            "log",
            "--at",
            "2026-12-15T14:01:00Z",
            "--state-dir",
        ])
        .arg(tmp.path())
        .env_clear()
        .output()?;
    assert!(
        log.status.success(),
        "{}",
        String::from_utf8_lossy(&log.stderr)
    );
    agent_supervisor_runtime::control::set_paused(store.paths(), true)?;
    for minute in [1, 2] {
        let report = run_pass(
            &store,
            ts(&format!("2026-12-15T14:0{minute}:00Z"))?,
            &StaticHerdr::failing("must not collect"),
            &StubAdapter::failing(AdapterId::Github, "must not collect"),
            &StubCodexbar::all_unavailable(),
            &RecordingDispatcher::failing("must not dispatch"),
        )?;
        assert_eq!(report.status, RunStatus::Paused);
        let observations: Value = store.load_observations()?.ok_or("observations")?;
        let passes = observations
            .get("passes")
            .and_then(Value::as_array)
            .ok_or("passes")?;
        assert_eq!(passes.len(), minute);
        assert_eq!(
            passes.last().and_then(|pass| pass.get("at")),
            Some(&json!(format!("2026-12-15T14:0{minute}:00Z")))
        );
    }
    assert_eq!(store.load_state()?.as_ref(), Some(&before));
    assert_eq!(fs::read_to_string(&legacy_file)?, record);
    Ok(())
}

#[test]
fn observation_persistence_warning_includes_the_underlying_error() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("run-observation-warning")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    agent_supervisor_runtime::control::set_paused(store.paths(), true)?;
    fs::write(tmp.join("observations.json"), b"{")?;
    let config = tmp.join("config.toml");
    fs::write(&config, b"version = 1\n")?;
    let output = bin_command()
        .args([
            "run",
            "--repo",
            "acme-corp/service",
            "--observation-only",
            "--json",
            "--config",
        ])
        .arg(&config)
        .arg("--state-dir")
        .arg(tmp.path())
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = serde_json::from_slice::<Value>(b"{")
        .err()
        .ok_or("expected JSON error")?;
    assert!(String::from_utf8(output.stderr)?.contains(&format!(
        "run: could not persist inspection observations: {expected}"
    )));
    Ok(())
}
