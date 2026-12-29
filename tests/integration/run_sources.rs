use std::{error::Error, fs, path::Path, process::Output};

use agent_supervisor_runtime::run::RunReport;
use serde_json::{Value, json};

use crate::{
    cli_support::{assert_success_json, bin_command, make_adapters_due},
    fakes::HERDR_EMPTY_FIXTURE,
    support,
    temp::TempDir,
    tools::{write_fake_bkt, write_fake_herdr, write_fake_linear},
};

mod blocked_scope;
mod collection;
mod config_merge;
mod config_validation;
mod discovery;
mod polling;

pub(crate) struct Harness(pub TempDir);

impl Harness {
    pub(crate) fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new("sources")?;
        let harness = Self(root);
        write_fake_herdr(harness.path(), harness.path(), HERDR_EMPTY_FIXTURE)?;
        support::write_executable(&harness.0.join("codexbar"), "#!/bin/sh\nexit 1\n")?;
        harness.linear_response(&serde_json::from_str(include_str!(
            "../fixtures/linear/complete.json"
        ))?)?;
        let original: Value = serde_json::from_str(
            &include_str!("../fixtures/bitbucket_cloud.json").replace("acme/", "acme-corp/"),
        )?;
        let mut responses = original.as_object().ok_or("fixture object")?.clone();
        for (path, response) in original.as_object().ok_or("fixture object")? {
            responses.insert(path.replace("/service/", "/web/"), response.clone());
        }
        responses.insert("/user".into(), json!({"uuid":"{user-id}"}));
        responses.insert(
            "/user/workspaces?pagelen=100".into(),
            json!({"values":[{"workspace":{"slug":"acme-corp"}}]}),
        );
        responses.insert("/workspaces/acme-corp/pullrequests/%7Buser-id%7D?state=OPEN&pagelen=50".into(), json!({"values":[
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/service"}}},
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/service"}}},
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/web"}}}
        ]}));
        harness.responses(&Value::Object(responses))?;
        Ok(harness)
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }

    pub(crate) fn linear_response(&self, response: &Value) -> Result<(), Box<dyn Error>> {
        write_fake_linear(self.path(), self.path(), &response.to_string(), true)?;
        Ok(())
    }

    pub(crate) fn responses(&self, responses: &Value) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("responses.json"), responses.to_string())?;
        write_fake_bkt(self.path(), self.path(), responses, "calls")
    }

    pub(crate) fn run(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        Ok(bin_command()
            .env_clear()
            .args(["run", "--dry-run", "--json", "--state-dir"])
            .arg(self.0.join("state"))
            .args(args)
            .env("HOME", self.path())
            .env("PATH", format!("{}:/usr/bin:/bin", self.path().display()))
            .output()?)
    }

    pub(crate) fn report(&self, args: &[&str]) -> Result<RunReport, Box<dyn Error>> {
        assert_success_json(&self.run(args)?, "run")
    }

    pub(crate) fn make_due(&self) -> Result<(), Box<dyn Error>> {
        make_adapters_due(&self.0.join("state"), false)
    }

    pub(crate) fn response_values(&self) -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::from_str(&fs::read_to_string(
            self.0.join("responses.json"),
        )?)?)
    }
}
