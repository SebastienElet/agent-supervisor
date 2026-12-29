use std::{error::Error, fs, path::PathBuf, process::Output};

use agent_supervisor_runtime::run::RunReport;
use serde_json::{Value, json};

use crate::{
    cli_support::{assert_success_json, assert_success_utf8, bin_command},
    temp::TempDir,
    tools::write_standard_fake_tools,
    workflow_fixtures::write_minimal_ticket_config,
};

use super::cursor_fixture_with_grok_bot;

pub(super) struct CliBudgetEnv {
    tmp: TempDir,
    config_dir: PathBuf,
    state_dir: PathBuf,
    gh_file: PathBuf,
    cursor_usage_file: PathBuf,
    path_env: String,
}

impl CliBudgetEnv {
    pub(super) fn new(label: &str, budget_toml: &str) -> Result<Self, Box<dyn Error>> {
        let tmp = TempDir::new(&format!("budget-cli-{label}"))?;
        let state_dir = tmp.join("state");
        let config_dir = tmp.join("config");
        write_minimal_ticket_config(&config_dir, budget_toml, "trusted", Some("work-bot"))?;

        let cursor_json = cursor_fixture_with_grok_bot(&json!(94.7))?;
        let tools =
            write_standard_fake_tools(tmp.path(), &tmp.join("bin"), true, Some(&cursor_json))?;
        Ok(Self {
            tmp,
            config_dir,
            state_dir,
            gh_file: tools.gh_file,
            cursor_usage_file: tools.cursor_usage_file,
            path_env: tools.path_env,
        })
    }

    pub(super) fn set_grok_usage(&self, used_percent: Option<f64>) -> Result<(), Box<dyn Error>> {
        if let Some(percent) = used_percent {
            fs::write(
                &self.cursor_usage_file,
                cursor_fixture_with_grok_bot(&json!(percent))?,
            )?;
        } else if self.cursor_usage_file.exists() {
            fs::remove_file(&self.cursor_usage_file)?;
        }
        Ok(())
    }

    pub(super) fn append_comment(&self, comment_id: &str) -> Result<(), Box<dyn Error>> {
        let mut gh: Value = serde_json::from_slice(&fs::read(&self.gh_file)?)?;
        let comments = gh
            .pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("expected comments array")?;
        comments.push(json!({
            "id": comment_id,
            "author": { "login": "reviewer" },
            "createdAt": "2026-12-15T14:05:00Z",
            "updatedAt": "2026-12-15T14:05:00Z"
        }));
        fs::write(&self.gh_file, serde_json::to_vec(&gh)?)?;
        Ok(())
    }

    pub(super) fn run_command(&self, extra_args: &[&str]) -> Result<Output, Box<dyn Error>> {
        Ok(bin_command()
            .args(extra_args)
            .args(["--no-issues", "--json", "--config"])
            .arg(self.config_dir.join("config.toml"))
            .arg("--state-dir")
            .arg(&self.state_dir)
            .env_clear()
            .env("HOME", self.tmp.path())
            .env("PATH", &self.path_env)
            .output()?)
    }

    pub(super) fn run_report(&self, extra_args: &[&str]) -> Result<RunReport, Box<dyn Error>> {
        assert_success_json(&self.run_command(extra_args)?, &format!("{extra_args:?}"))
    }

    fn inspect_output(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        Ok(bin_command()
            .args(args)
            .arg("--state-dir")
            .arg(&self.state_dir)
            .env_clear()
            .env("HOME", self.tmp.path())
            .env("PATH", &self.path_env)
            .output()?)
    }

    pub(super) fn top_snapshot(&self, view: &str) -> Result<String, Box<dyn Error>> {
        let output = self.inspect_output(&["top", "--snapshot", "--dry-run", "--view", view])?;
        assert_success_utf8(&output, "top")
    }

    pub(super) fn status_json(&self) -> Result<Value, Box<dyn Error>> {
        let output = self.inspect_output(&["status", "--json", "--dry-run"])?;
        assert_success_json(&output, "status")
    }
}
