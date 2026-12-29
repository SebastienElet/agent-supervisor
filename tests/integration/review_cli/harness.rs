use std::{
    error::Error,
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::Value;

use crate::{cli_support::bin_command, temp::TempDir};

use super::{
    harness_tools::{write_config, write_tools},
    repo_template::{clean_repo_template, init_service_repo},
};

pub(super) type TestResult = Result<(), Box<dyn Error>>;

pub(super) struct Harness {
    pub root: TempDir,
    pub git: String,
}

pub(super) fn checked(command: &mut Command) -> Result<String, Box<dyn Error>> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl Harness {
    pub(super) fn new(needs_fix: bool) -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new("review-cli")?;
        for dir in ["bin", "checkout", "agent", "engine", "trusted", "remote"] {
            fs::create_dir_all(root.join(dir))?;
        }
        let git = if needs_fix {
            let git = checked(Command::new("/bin/sh").args(["-c", "command -v git"]))?;
            let _ = init_service_repo(&git, root.path(), "bad\n")?;
            git
        } else {
            let template = clean_repo_template()?;
            let remote_url = root.join("remote").to_string_lossy().into_owned();
            for (rel, bytes) in &template.files {
                let dst = root.join(rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                if rel == Path::new("checkout/.git/config") {
                    let config = String::from_utf8(bytes.clone())?
                        .replace(&template.origin_placeholder, &remote_url);
                    fs::write(dst, config)?;
                } else {
                    fs::write(dst, bytes)?;
                }
            }
            template.git.clone()
        };
        let harness = Self { root, git };
        write_tools(harness.root.path(), &harness.git)?;
        write_config(harness.root.path())?;
        Ok(harness)
    }

    pub(super) fn git(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        checked(
            Command::new(&self.git)
                .arg("-C")
                .arg(self.root.join("checkout"))
                .args(args),
        )
    }

    pub(super) fn review_command(
        &self,
        config_flag: &str,
        config_rel: &str,
    ) -> Result<Command, Box<dyn Error>> {
        let path = std::env::join_paths(std::iter::once(self.root.join("bin")).chain(
            std::env::split_paths(&std::env::var_os("PATH").ok_or("PATH")?),
        ))?;
        let mut cmd = bin_command();
        cmd.args(["review", config_flag])
            .arg(self.root.join(config_rel))
            .args([
                "--context",
                "work",
                "--repo",
                "acme-corp/service",
                "--bot",
                "1001",
                "--pr",
                "7",
                "--state-dir",
            ])
            .arg(self.root.join("state"))
            .env("HOME", self.root.join("engine"))
            .env("PATH", path);
        Ok(cmd)
    }

    pub(super) fn run(&self) -> Result<Output, Box<dyn Error>> {
        let mut cmd = self.review_command("--config-dir", "trusted")?;
        Ok(cmd
            .env("GH_TOKEN", "neutral-engine-token")
            .env("BKT_TOKEN", "neutral-engine-token")
            .env("ENGINE_SECRET", "neutral-fixture")
            .output()?)
    }
}

pub(super) fn assert_review_status(output: &Output, expected: &str) -> TestResult {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?
            .get("status")
            .cloned()
            .ok_or("status")?,
        expected,
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(())
}
