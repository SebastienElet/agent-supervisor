use std::{error::Error, fs};

use crate::{cli_support::bin_command, workflow_fixtures::BASE_WORKFLOW_TOML};

use super::CliHarness;

#[test]
fn validate_explains_missing_configuration() -> Result<(), Box<dyn Error>> {
    let output = bin_command()
        .args(["validate", "--config-dir", "/nonexistent-workflow-config"])
        .output()?;
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr)?;
    assert!(message.contains("cannot read"), "{message}");
    Ok(())
}

#[test]
fn validate_explains_missing_home_without_an_explicit_directory() -> Result<(), Box<dyn Error>> {
    let output = bin_command().arg("validate").env_remove("HOME").output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("supply --config-dir PATH"));
    Ok(())
}

#[test]
fn valid_cli_and_default_home_directory() -> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    let output = harness.validate()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)?.contains("valid"));
    let home = harness.0.join("home");
    let config = home.join(".config/agent-supervisor");
    fs::create_dir_all(config.join("prompts"))?;
    for path in ["config.toml", "prompts/start.md"] {
        fs::copy(harness.0.join(path), config.join(path))?;
    }
    let output = bin_command().arg("validate").env("HOME", home).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn validate_cli_reports_diagnostics_for_untrusted_paths_overrides_and_budget()
-> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    harness.write(&BASE_WORKFLOW_TOML.replace("prompts/start.md", "../start.md"))?;
    harness.assert_validate_rejects("invalid trusted relative path")?;

    harness.write(&format!(
        "{BASE_WORKFLOW_TOML}\n[budget]\nmax_grok_bot_usage_percent = 0\n"
    ))?;
    harness.assert_validate_rejects("max_grok_bot_usage_percent")?;

    harness.write(&BASE_WORKFLOW_TOML.replace(
        "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"",
        "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"\npermissions = [\"approve\"]",
    ))?;
    harness.assert_validate_rejects("unknown field")?;

    harness.write("[broken")?;
    harness.assert_validate_rejects("config.toml")?;
    harness.write(BASE_WORKFLOW_TOML)?;

    fs::create_dir(harness.0.join(".git"))?;
    harness.assert_validate_rejects("outside worktrees")?;
    Ok(())
}

#[test]
fn review_cli_help_lists_supported_forges_and_rejects_unknown_forge() -> Result<(), Box<dyn Error>>
{
    let help = bin_command().args(["review", "--help"]).output()?;
    assert!(help.status.success());
    let stdout = String::from_utf8(help.stdout)?;
    assert!(stdout.contains("github"), "{stdout}");
    assert!(stdout.contains("bitbucket"), "{stdout}");
    assert!(stdout.contains("--ignore-user-config"), "{stdout}");
    assert!(stdout.contains("--ignore-rules"), "{stdout}");
    assert!(stdout.contains("prompt_files"), "{stdout}");

    let rejected = bin_command()
        .args([
            "review",
            "--config-dir",
            "/tmp",
            "--context",
            "work",
            "--forge",
            "gitlab",
            "--repo",
            "acme-corp/api",
            "--bot",
            "1001",
            "--pr",
            "1",
        ])
        .output()?;
    assert!(!rejected.status.success());
    Ok(())
}
