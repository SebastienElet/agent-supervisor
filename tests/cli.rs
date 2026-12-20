use std::{error::Error, process::Command};

#[test]
fn help_lists_the_supervisor_commands() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("--help")
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = String::from_utf8(output.stdout)?;
    for command in ["route", "digest", "run", "validate"] {
        assert!(
            help.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "{command} is missing from help: {help}"
        );
    }
    Ok(())
}

#[test]
fn run_help_exposes_dry_run_and_json_flags() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["run", "--help"])
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = String::from_utf8(output.stdout)?;
    for flag in ["--dry-run", "--json", "--repo", "--state-dir"] {
        assert!(
            help.contains(flag),
            "{flag} is missing from `run --help`: {help}"
        );
    }
    Ok(())
}
