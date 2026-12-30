use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_runtime::self_update::{
    SelfUpdateReport, SelfUpdateRunConfig, run_with_runner,
};

use crate::runtime_support::temp_root::TempRoot;

pub(super) use super::git_fixture::{TestGitRunner, git};
use super::git_fixture::{build_initial_binary, git_stdout, remote_arg, write_crate};

pub(super) struct TempCheckout {
    root: TempRoot,
    pub(super) checkout: PathBuf,
    writer: PathBuf,
}

impl TempCheckout {
    pub(super) fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let root = TempRoot::new("self-update", name)?;
        let remote = root.join("origin.git");
        let checkout = root.join("checkout");
        let writer = root.join("writer");

        git(
            root.path(),
            &["init", "--bare", "--initial-branch=main", "origin.git"],
        )?;
        git(
            root.path(),
            &["clone", remote_arg(&remote)?.as_str(), "writer"],
        )?;
        git(&writer, &["config", "user.name", "Test Bot"])?;
        git(&writer, &["config", "user.email", "test@example.invalid"])?;

        write_crate(&writer, "1.0.0", "println!(\"agent-supervisor 1.0.0\");")?;
        git(&writer, &["add", "."])?;
        git(&writer, &["commit", "-m", "chore: initial release"])?;
        git(&writer, &["push", "-u", "origin", "main"])?;

        git(
            root.path(),
            &["clone", remote_arg(&remote)?.as_str(), "checkout"],
        )?;
        git(&checkout, &["config", "user.name", "Test Bot"])?;
        git(&checkout, &["config", "user.email", "test@example.invalid"])?;

        build_initial_binary(&checkout)?;
        Ok(Self {
            root,
            checkout,
            writer,
        })
    }

    pub(super) fn root_path(&self) -> &Path {
        self.root.path()
    }

    pub(super) fn push_main_commit(
        &self,
        version: &str,
        body: &str,
    ) -> Result<String, Box<dyn Error>> {
        write_crate(&self.writer, version, body)?;
        git(&self.writer, &["add", "."])?;
        git(
            &self.writer,
            &["commit", "-m", &format!("feat: release {version}")],
        )?;
        git(&self.writer, &["push", "origin", "main"])?;
        git_stdout(&self.writer, &["rev-parse", "HEAD"])
    }

    pub(super) fn checkout_head(&self) -> Result<String, Box<dyn Error>> {
        git_stdout(&self.checkout, &["rev-parse", "HEAD"])
    }

    pub(super) fn binary_path(&self) -> PathBuf {
        self.checkout
            .join("target")
            .join("release")
            .join(format!("agent-supervisor{}", std::env::consts::EXE_SUFFIX))
    }

    pub(super) fn run_binary_version(&self) -> Result<String, Box<dyn Error>> {
        let output = Command::new(self.binary_path()).arg("--version").output()?;
        if !output.status.success() {
            return Err(format!(
                "binary exited {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    pub(super) fn run_update(&self) -> SelfUpdateReport {
        self.run_update_from(None)
    }

    pub(super) fn run_update_from(&self, current_exe: Option<PathBuf>) -> SelfUpdateReport {
        self.run_update_with_config(current_exe, None)
    }

    pub(super) fn run_update_with_config(
        &self,
        current_exe: Option<PathBuf>,
        config_dir: Option<PathBuf>,
    ) -> SelfUpdateReport {
        let config = SelfUpdateRunConfig {
            checkout: Some(self.checkout.clone()),
            current_exe,
            config_dir,
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(120),
        };
        run_with_runner(&config, &TestGitRunner)
    }
}
