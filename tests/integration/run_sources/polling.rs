use super::*;

#[test]
fn tick_dry_run_collects_without_creating_state_or_dispatch_configuration()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let state = h.0.join("preview-state");
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .env_clear()
        .args(["tick", "--dry-run", "--json", "--state-dir"])
        .arg(&state)
        .args(["--linear-team", "ACME"])
        .env("HOME", &h.0)
        .env("PATH", format!("{}:/usr/bin:/bin", h.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: RunReport = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report.plan.as_ref().ok_or("plan")?.items.len(), 1);
    assert_eq!(report.counters.wakeups, 0);
    assert!(report.preview);
    assert!(!state.exists());
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .env_clear()
        .args(["tick", "--json", "--state-dir"])
        .arg(&state)
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("--dry-run is required"));
    assert!(!state.exists());
    Ok(())
}
