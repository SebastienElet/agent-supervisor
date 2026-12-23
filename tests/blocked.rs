use std::{error::Error, process::Command};

#[test]
fn cli_exposes_and_validates_blocked_after_secs() -> Result<(), Box<dyn Error>> {
    let help = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["run", "--help"])
        .output()?;
    assert!(help.status.success());
    let help_text = String::from_utf8(help.stdout)?;
    assert!(help_text.contains("--blocked-after-secs"));

    let zero = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--blocked-after-secs",
            "0",
        ])
        .output()?;
    assert_eq!(zero.status.code(), Some(1));
    assert!(zero.stdout.is_empty());
    assert!(!zero.stderr.is_empty());
    Ok(())
}
