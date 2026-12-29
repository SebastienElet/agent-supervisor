use std::{error::Error, fs, path::Path, process::Output};

use serde_json::Value;

use crate::{
    cli_support::{assert_success_json, bin_command},
    temp::TempDir,
    workflow_fixtures::BASE_WORKFLOW_TOML,
};

mod explain;
mod validate;

pub(crate) struct CliHarness(pub TempDir);

impl CliHarness {
    pub(crate) fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new("workflow-cli")?;
        fs::create_dir_all(root.join("prompts"))?;
        let harness = Self(root);
        harness.write(BASE_WORKFLOW_TOML)?;
        fs::write(
            harness.0.join("prompts/start.md"),
            "Implement {{ticket.id}} in {{repo}}.",
        )?;
        fs::write(harness.0.join("prompts/api.md"), "Review {{repo}}.")?;
        Ok(harness)
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }

    pub(crate) fn write(&self, body: &str) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("config.toml"), body)?;
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<Output, Box<dyn Error>> {
        Ok(bin_command()
            .args(["validate", "--config-dir"])
            .arg(self.path())
            .output()?)
    }

    pub(crate) fn explain_json(&self, extra_args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let output = bin_command()
            .args(["explain", "--json", "--config-dir"])
            .arg(self.path())
            .args(extra_args)
            .arg("--state-dir")
            .arg(self.0.join("state"))
            .output()?;
        assert_success_json(&output, "explain")
    }

    pub(crate) fn assert_validate_rejects(&self, diagnostic: &str) -> Result<(), Box<dyn Error>> {
        let output = self.validate()?;
        assert!(
            !output.status.success(),
            "validate accepted invalid configuration"
        );
        let message = String::from_utf8(output.stderr)?;
        assert!(
            message.contains(diagnostic),
            "expected {diagnostic:?}: {message}"
        );
        assert!(output.stdout.is_empty());
        Ok(())
    }
}
