use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use agent_supervisor_runtime::run::RunReport;
use serde_json::Value;

use crate::{
    cli_support::{assert_success_json, assert_success_utf8},
    temp::{TempDir, run_git, scrub_supervisor_and_git_env},
    tools::write_standard_fake_tools,
    workflow_fixtures::write_minimal_ticket_config,
};

mod config_validation;
mod dispatch_failure;
mod lifecycle;
mod lifecycle_guards;
mod seed;

pub(crate) struct SelfUpdateCliEnv {
    pub root: TempDir,
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub checkout: PathBuf,
    pub writer: PathBuf,
    pub symlink_bin: PathBuf,
    pub installed_bin: PathBuf,
    pub path_env: String,
    pub cargo_bin: PathBuf,
}

impl SelfUpdateCliEnv {
    pub(crate) fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new(&format!("cli-self-update-{name}"))?;
        let bin_dir = root.join("bin");
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        fs::create_dir_all(&bin_dir)?;
        fs::create_dir_all(config_dir.join("prompts"))?;

        let (checkout, writer) = seed::init_git_repos(root.path())?;

        let cargo_bin = PathBuf::from(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        seed::install_cached_initial_binary(&cargo_bin, &checkout)?;

        let symlink_bin = root.join("installed-agent-supervisor");
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            checkout
                .join("target")
                .join("release")
                .join("agent-supervisor"),
            &symlink_bin,
        )?;

        let installed_bin = bin_dir.join(format!("agent-supervisor{}", env::consts::EXE_SUFFIX));
        fs::copy(env!("CARGO_BIN_EXE_agent-supervisor"), &installed_bin)?;
        let tools = write_standard_fake_tools(root.path(), &bin_dir, true, None)?;

        let instance = Self {
            root,
            config_dir,
            state_dir,
            checkout,
            writer,
            symlink_bin,
            installed_bin,
            path_env: tools.path_env,
            cargo_bin,
        };
        instance.write_config(None)?;
        Ok(instance)
    }

    pub(crate) fn write_config(
        &self,
        self_update_toml: Option<&str>,
    ) -> Result<(), Box<dyn Error>> {
        write_minimal_ticket_config(
            &self.config_dir,
            self_update_toml.unwrap_or_default(),
            "observe",
            None,
        )
    }

    pub(crate) fn enable_self_update(&self) -> Result<(), Box<dyn Error>> {
        let checkout = self.checkout.to_str().ok_or("non-UTF-8 checkout path")?;
        self.write_config(Some(&format!("[self_update]\ncheckout = \"{checkout}\"\n")))
    }

    pub(crate) fn push_main(&self, version: &str, body: &str) -> Result<String, Box<dyn Error>> {
        seed::write_crate(&self.writer, version, body)?;
        run_git(&self.writer, &["add", "."])?;
        run_git(&self.writer, &["commit", "-m", &format!("feat: {version}")])?;
        run_git(&self.writer, &["push", "origin", "main"])?;
        run_git(&self.writer, &["rev-parse", "HEAD"])
    }

    pub(crate) fn checkout_head(&self) -> Result<String, Box<dyn Error>> {
        run_git(&self.checkout, &["rev-parse", "HEAD"])
    }

    pub(crate) fn run_installed_binary(&self) -> Result<String, Box<dyn Error>> {
        let output = Command::new(&self.symlink_bin).arg("--version").output()?;
        Ok(assert_success_utf8(&output, "installed binary")?
            .trim()
            .to_owned())
    }

    pub(crate) fn cli_with_cargo(
        &self,
        cargo: &Path,
        args: &[&str],
    ) -> Result<Output, Box<dyn Error>> {
        let mut command = Command::new(&self.installed_bin);
        scrub_supervisor_and_git_env(&mut command);
        Ok(command
            .args(args)
            .env("PATH", &self.path_env)
            .env("CARGO", cargo)
            .output()?)
    }

    pub(crate) fn cli(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        self.cli_with_cargo(&self.cargo_bin, args)
    }

    fn run_pass_raw(&self, extra_args: &[&str]) -> Result<Output, Box<dyn Error>> {
        let config = self.config_dir.join("config.toml");
        let mut args = vec!["run", "--observation-only", "--no-issues"];
        args.extend_from_slice(extra_args);
        args.extend_from_slice(&[
            "--config",
            config.to_str().ok_or("config path")?,
            "--state-dir",
            self.state_dir.to_str().ok_or("state path")?,
        ]);
        self.cli(&args)
    }

    pub(crate) fn run_pass_json(&self) -> Result<RunReport, Box<dyn Error>> {
        assert_success_json(&self.run_pass_raw(&["--json"])?, "run")
    }

    pub(crate) fn run_pass_human(&self) -> Result<String, Box<dyn Error>> {
        assert_success_utf8(&self.run_pass_raw(&[])?, "run")
    }

    pub(crate) fn status_json(&self) -> Result<Value, Box<dyn Error>> {
        let output = self.cli(&[
            "status",
            "--json",
            "--state-dir",
            self.state_dir.to_str().ok_or("state path")?,
        ])?;
        assert_success_json(&output, "status")
    }

    pub(crate) fn top_snapshot(&self, view: &str) -> Result<String, Box<dyn Error>> {
        let output = self.cli(&[
            "top",
            "--snapshot",
            "--view",
            view,
            "--state-dir",
            self.state_dir.to_str().ok_or("state path")?,
        ])?;
        assert_success_utf8(&output, "top")
    }
}
