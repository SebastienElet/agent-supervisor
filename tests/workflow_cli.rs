use std::{error::Error, process::Command};

#[test]
fn validate_explains_missing_configuration() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["validate", "--config-dir", "/nonexistent-workflow-config"])
        .output()?;
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr)?;
    assert!(message.contains("cannot read"), "{message}");
    Ok(())
}

#[test]
fn validate_explains_missing_home_without_an_explicit_directory() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("validate")
        .env_remove("HOME")
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("supply --config-dir PATH"));
    Ok(())
}
