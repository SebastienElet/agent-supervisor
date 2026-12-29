use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Output,
};

use agent_supervisor_runtime::run::RunReport;
use serde_json::{Value, json};

use crate::{
    cli_support::{assert_success_json, bin_command, make_adapters_due},
    fakes::{GITHUB_COMPLETE_FIXTURE, HERDR_EMPTY_FIXTURE},
    support,
    temp::TempDir,
    tools::{write_fake_bkt, write_fake_gh, write_fake_herdr, write_fake_linear},
};

mod all_sources;
mod single_source;

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

pub(crate) struct Harness(pub TempDir);

impl Harness {
    pub(crate) fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new(&format!("combined-{label}"))?;
        let harness = Self(root);
        write_fake_herdr(harness.path(), harness.path(), HERDR_EMPTY_FIXTURE)?;
        support::write_executable(&harness.0.join("codexbar"), "#!/bin/sh\nexit 1\n")?;
        harness.github_response(&Self::default_github_fixture()?)?;
        harness.linear_response(&serde_json::from_str(include_str!(
            "../fixtures/linear/complete.json"
        ))?)?;
        harness.bitbucket_responses(&Self::default_bitbucket_fixture()?)?;
        Ok(harness)
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }

    pub(crate) fn default_github_fixture() -> Result<Value, Box<dyn Error>> {
        let mut graphql: Value = serde_json::from_str(GITHUB_COMPLETE_FIXTURE)?;
        let data = graphql
            .get_mut("data")
            .and_then(Value::as_object_mut)
            .ok_or("github data object")?;
        data.remove("r1");
        if let Some(name) = graphql.pointer_mut("/data/r0/nameWithOwner") {
            *name = json!("acme-corp/gh-service");
        }
        Ok(graphql)
    }

    pub(crate) fn default_bitbucket_fixture() -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::from_str(
            &include_str!("../fixtures/bitbucket_cloud.json").replace("acme/", "acme-corp/"),
        )?)
    }

    pub(crate) fn github_response(&self, response: &Value) -> TestResult {
        write_fake_gh(
            self.path(),
            self.path(),
            &response.to_string(),
            Some(&self.0.join("gh-calls")),
        )?;
        Ok(())
    }

    pub(crate) fn linear_response(&self, response: &Value) -> TestResult {
        write_fake_linear(self.path(), self.path(), &response.to_string(), false)?;
        Ok(())
    }

    pub(crate) fn bitbucket_responses(&self, responses: &Value) -> TestResult {
        write_fake_bkt(self.path(), self.path(), responses, "bkt-calls")
    }

    pub(crate) fn run_bin(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        Ok(bin_command()
            .env_clear()
            .args(args)
            .env("HOME", self.path())
            .env("PATH", format!("{}:/usr/bin:/bin", self.path().display()))
            .output()?)
    }

    pub(crate) fn run_pass(&self, extra_args: &[&str]) -> Result<RunReport, Box<dyn Error>> {
        let state_dir = self.0.join("state");
        let state_str = state_dir.to_str().ok_or("state path")?;
        let mut args = vec!["run", "--dry-run", "--json", "--state-dir", state_str];
        args.extend_from_slice(extra_args);
        assert_success_json(&self.run_bin(&args)?, "run")
    }

    pub(crate) fn make_due(&self) -> TestResult {
        make_adapters_due(&self.0.join("state"), true)
    }

    pub(crate) fn write_config(dir: &Path, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        fs::create_dir_all(dir)?;
        let path = dir.join("config.toml");
        fs::write(&path, body)?;
        Ok(path)
    }

    pub(crate) fn add_events_on_all_sources(&self) -> Result<Value, Box<dyn Error>> {
        let mut github = Self::default_github_fixture()?;
        github
            .pointer_mut("/data/r0/issues/nodes/0/comments/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("github issue comments")?
            .push(json!({
                "id": "IC_kwDO_issue_101_2",
                "createdAt": "2026-12-15T14:10:00Z",
                "updatedAt": "2026-12-15T14:10:00Z",
                "author": {"login": "bob"}
            }));
        self.github_response(&github)?;

        let mut linear: Value =
            serde_json::from_str(include_str!("../fixtures/linear/complete.json"))?;
        linear
            .pointer_mut("/data/issues/nodes/0/comments/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("linear comments")?
            .push(json!({
                "id": "11111111-2222-4333-8444-555555555555",
                "user": {"id": "c3201086-0134-4a90-b2d0-224aff570759"},
                "createdAt": "2026-12-15T14:10:00.000Z",
                "updatedAt": "2026-12-15T14:10:00.000Z"
            }));
        self.linear_response(&linear)?;

        let mut bitbucket = Self::default_bitbucket_fixture()?;
        bitbucket
            .get_mut("/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100")
            .and_then(|resp| resp.get_mut("values"))
            .and_then(Value::as_array_mut)
            .ok_or("bitbucket comments")?
            .push(json!({
                "id": 99,
                "user": {"uuid": "{reviewer}"},
                "created_on": "2026-12-16T11:00:00Z",
                "updated_on": "2026-12-16T11:00:00Z",
                "deleted": false
            }));
        self.bitbucket_responses(&bitbucket)?;
        Ok(github)
    }
}
