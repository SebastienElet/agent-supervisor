use std::error::Error;

use agent_supervisor_runtime::run::RunReport;

use crate::cli_support::{assert_success_json, bin_command};

use super::Harness;

#[test]
fn tick_dry_run_collects_without_creating_state_or_dispatch_configuration()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let state = h.0.join("preview-state");
    let output = bin_command()
        .env_clear()
        .args(["tick", "--dry-run", "--json", "--state-dir"])
        .arg(&state)
        .args(["--linear-team", "ACME"])
        .env("HOME", h.path())
        .env("PATH", format!("{}:/usr/bin:/bin", h.path().display()))
        .output()?;
    let report: RunReport = assert_success_json(&output, "tick")?;
    assert_eq!(report.plan.as_ref().ok_or("plan")?.items.len(), 1);
    assert_eq!(report.counters.wakeups, 0);
    assert!(report.preview);
    assert!(!state.exists());
    let output = bin_command()
        .env_clear()
        .args(["tick", "--json", "--state-dir"])
        .arg(&state)
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("--dry-run is required"));
    assert!(!state.exists());
    Ok(())
}
