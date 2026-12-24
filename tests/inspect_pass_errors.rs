use std::{error::Error, fs, path::Path, path::PathBuf, process::Command};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};

fn temporary_root(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!(
        "supervisor-inspect-pass-errors-{name}-{}",
        std::process::id()
    ));
    if root.exists() {
        fs::remove_dir_all(&root)?;
    }
    fs::create_dir_all(&root)?;
    Ok(root)
}

fn write_pass_history(
    root: &Path,
    passes: &serde_json::Value,
    updated_at: &str,
) -> Result<(), Box<dyn Error>> {
    let store = StateStore::new(root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("test lock busy".into());
    };
    lock.save_state(&MachineState::empty(
        RunMode::Live,
        Timestamp::parse(updated_at)?,
    ))?;
    lock.release()?;
    let observations = serde_json::json!({
        "passes": passes,
        "state_updated_at": updated_at,
        "queue": [],
        "sources": {}
    });
    fs::write(
        root.join("observations.json"),
        serde_json::to_vec_pretty(&observations)?,
    )?;
    Ok(())
}

fn run_status(root: &Path, at: &str) -> Result<String, Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "status",
            "--state-dir",
            root.to_str().ok_or("root path")?,
            "--at",
            at,
        ])
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn run_top_snapshot(root: &Path, view: &str, at: &str) -> Result<String, Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "top",
            "--snapshot",
            "--view",
            view,
            "--state-dir",
            root.to_str().ok_or("root path")?,
            "--at",
            at,
        ])
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn resolved_transient_pass_failures_leave_active_alerts_while_events_retain_counts()
-> Result<(), Box<dyn Error>> {
    let root = temporary_root("resolved-transient")?;
    let passes = serde_json::json!([
        {
            "at": "2026-12-01T09:58:00Z",
            "outcome": "evaluated",
            "errors": ["github_adapter_failed"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "failed",
            "errors": ["session_snapshot_failed"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "evaluated",
            "errors": [],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(&root, &passes, "2026-12-01T10:02:00Z")?;

    let digest = run_status(&root, "2026-12-01T10:03:00Z")?;
    assert!(digest.contains("Alerts     none"), "{digest}");
    assert!(
        digest.contains("Work       No active work items or alerts."),
        "{digest}"
    );
    assert!(!digest.contains("Supervisor pass"), "{digest}");
    assert!(!digest.contains("session_snapshot_failed"), "{digest}");
    assert!(!digest.contains("github_adapter_failed"), "{digest}");
    assert!(
        digest.contains("Passes     3 recorded, 2 failed/errors"),
        "{digest}"
    );

    let attention = run_top_snapshot(&root, "attention", "2026-12-01T10:03:00Z")?;
    assert!(!attention.contains("Supervisor pass"), "{attention}");
    let header_line = attention.lines().next().unwrap_or_default();
    assert!(!header_line.contains("ERR"), "{header_line}");

    let all = run_top_snapshot(&root, "all", "2026-12-01T10:03:00Z")?;
    assert!(all.contains("RECENT (2)"), "{all}");
    assert!(all.contains("Supervisor pass"), "{all}");

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn ongoing_pass_failure_streak_shows_timestamp_age_and_error_reason_only_for_active_streak()
-> Result<(), Box<dyn Error>> {
    let root = temporary_root("ongoing-streak")?;
    let passes = serde_json::json!([
        {
            "at": "2026-12-01T09:56:00Z",
            "outcome": "failed",
            "errors": ["old_resolved_error"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T09:58:00Z",
            "outcome": "evaluated",
            "errors": [],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "failed",
            "errors": ["network_timeout"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "failed",
            "errors": ["session_snapshot_failed"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(&root, &passes, "2026-12-01T09:58:00Z")?;

    let digest = run_status(&root, "2026-12-01T10:03:30Z")?;
    assert!(digest.contains("Alerts     2 error(s)"), "{digest}");
    assert!(!digest.contains("old_resolved_error"), "{digest}");
    assert!(!digest.contains("Pass-level information"), "{digest}");

    let latest_idx = digest
        .lines()
        .position(|line| line.contains("session_snapshot_failed"))
        .ok_or("missing latest failure row")?;
    let previous_idx = digest
        .lines()
        .position(|line| line.contains("network_timeout"))
        .ok_or("missing streak failure row")?;
    assert!(
        latest_idx < previous_idx,
        "expected newest first:\n{digest}"
    );

    let latest_row = digest.lines().nth(latest_idx).ok_or("latest row")?;
    assert!(latest_row.contains("ERROR"), "{latest_row}");
    assert!(latest_row.contains("2026-12-01T10:02:00Z"), "{latest_row}");
    assert!(latest_row.contains("1m"), "{latest_row}");

    let previous_row = digest.lines().nth(previous_idx).ok_or("previous row")?;
    assert!(previous_row.contains("ERROR"), "{previous_row}");
    assert!(
        previous_row.contains("2026-12-01T10:00:00Z"),
        "{previous_row}"
    );
    assert!(previous_row.contains("3m"), "{previous_row}");
    assert!(
        digest.contains("Passes     4 recorded, 3 failed/errors"),
        "{digest}"
    );

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn wakeup_failures_empty_error_code_and_clock_skew_format_cleanly() -> Result<(), Box<dyn Error>> {
    let root = temporary_root("edge-cases")?;
    let ongoing = serde_json::json!([
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "failed",
            "errors": ["webhook_http_502"],
            "failed_wakeup": true,
            "webhook_rejected_status": 502,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "failed",
            "errors": ["wakeup_delivery_failed"],
            "failed_wakeup": true,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:05:00Z",
            "outcome": "failed",
            "errors": [],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(&root, &ongoing, "2026-12-01T09:58:00Z")?;

    let digest = run_status(&root, "2026-12-01T10:03:00Z")?;
    assert!(digest.contains("Alerts     3 error(s)"), "{digest}");
    assert!(
        digest.contains("2026-12-01T10:00:00Z · Grok Bot · HTTP 502"),
        "{digest}"
    );
    assert!(
        digest.contains("2026-12-01T10:02:00Z · Delivery uncertain (wakeup_delivery_failed)"),
        "{digest}"
    );
    let skewed_row = digest
        .lines()
        .find(|line| line.contains("2026-12-01T10:05:00Z · pass failed"))
        .ok_or("missing empty-errors skewed row")?;
    assert!(
        skewed_row.contains(" -       2026-12-01T10:05:00Z"),
        "{skewed_row}"
    );

    let resolved = serde_json::json!([
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "failed",
            "errors": ["webhook_http_502"],
            "failed_wakeup": true,
            "webhook_rejected_status": 502,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "evaluated",
            "errors": [],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(&root, &resolved, "2026-12-01T10:02:00Z")?;
    let resolved_digest = run_status(&root, "2026-12-01T10:03:00Z")?;
    assert!(
        resolved_digest.contains("Alerts     none"),
        "{resolved_digest}"
    );
    assert!(!resolved_digest.contains("HTTP 502"), "{resolved_digest}");
    assert!(
        resolved_digest.contains("Passes     2 recorded, 1 failed/errors"),
        "{resolved_digest}"
    );

    fs::remove_dir_all(root)?;
    Ok(())
}
