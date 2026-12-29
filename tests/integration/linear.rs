use std::{error::Error, path::Path};

use agent_supervisor_collect::linear::LinearPass;
use agent_supervisor_domain::AdapterId;
use agent_supervisor_runtime::run::{RunReport, RunStatus};
use agent_supervisor_store::store::{RunMode, StateStore};
use serde::de::DeserializeOwned;

use crate::{
    cli_support::{assert_success_json, bin_command},
    fakes::{GITHUB_COMPLETE_FIXTURE, HERDR_EMPTY_FIXTURE},
    temp::TempDir,
    tools::write_executable_in,
};

const COMPLETE: &str = include_str!("../fixtures/linear/complete.json");

fn write_script(dir: &Path, name: &str, body: &str) -> Result<(), Box<dyn Error>> {
    write_executable_in(dir, name, &format!("#!/bin/sh\nset -eu\n{body}\n"))?;
    Ok(())
}

fn run_json_cli<T: DeserializeOwned>(
    dir: &Path,
    args: &[&str],
    state_dir: Option<&Path>,
) -> Result<T, Box<dyn Error>> {
    let mut cmd = bin_command();
    cmd.args(args);
    if let Some(state) = state_dir {
        cmd.arg("--state-dir").arg(state);
    }
    let output = cmd
        .env("HOME", dir)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .output()?;
    assert_success_json(&output, &format!("{args:?}"))
}

#[test]
fn standalone_command_and_run_flags_are_usable() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("linear-cli-test")?;
    write_script(
        dir.path(),
        "linear",
        &format!("cat <<'LINEAR_RESPONSE'\n{COMPLETE}\nLINEAR_RESPONSE"),
    )?;
    let pass: LinearPass = run_json_cli(
        dir.path(),
        &["digest-linear", "--team", "ENG", "--json"],
        None,
    )?;
    assert_eq!(pass.result.tickets().len(), 1);

    write_script(
        dir.path(),
        "herdr",
        &format!("cat <<'HERDR_RESPONSE'\n{HERDR_EMPTY_FIXTURE}\nHERDR_RESPONSE"),
    )?;
    write_script(dir.path(), "codexbar", "exit 1")?;
    let report: RunReport = run_json_cli(
        dir.path(),
        &["run", "--linear-team", "ENG", "--dry-run", "--json"],
        Some(dir.path()),
    )?;
    assert_eq!(report.status, RunStatus::BaselineInitialized);
    Ok(())
}

#[test]
fn combined_repo_and_linear_team_flags_are_usable() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("linear-cli-combined")?;
    write_script(
        dir.path(),
        "linear",
        &format!("cat <<'LINEAR_RESPONSE'\n{COMPLETE}\nLINEAR_RESPONSE"),
    )?;
    write_script(
        dir.path(),
        "herdr",
        &format!("cat <<'HERDR_RESPONSE'\n{HERDR_EMPTY_FIXTURE}\nHERDR_RESPONSE"),
    )?;
    write_script(dir.path(), "codexbar", "exit 1")?;
    write_script(
        dir.path(),
        "gh",
        &format!(
            "printf 'HTTP/2.0 200 OK\\n\\n'\ncat <<'GITHUB_RESPONSE'\n{GITHUB_COMPLETE_FIXTURE}\nGITHUB_RESPONSE"
        ),
    )?;
    let combined_state = dir.join("combined-state");
    let combined: RunReport = run_json_cli(
        dir.path(),
        &[
            "run",
            "--repo",
            "acme/service",
            "--linear-team",
            "ENG",
            "--no-issues",
            "--min-remaining-percent",
            "10",
            "--dry-run",
            "--json",
        ],
        Some(&combined_state),
    )?;
    assert_eq!(combined.status, RunStatus::BaselineInitialized);
    let state = StateStore::new(combined_state, RunMode::DryRun)
        .load_state()?
        .ok_or("combined state")?;
    assert!(state.adapter_memory(AdapterId::Github).is_some());
    assert!(state.adapter_memory(AdapterId::Linear).is_some());
    Ok(())
}
