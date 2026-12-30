use std::{error::Error, path::Path, sync::OnceLock, time::Duration};

use agent_supervisor_process::command::{CommandOutput, execute_command};
use agent_supervisor_runtime::self_update::{SelfUpdateRunner, SystemSelfUpdateRunner};

pub(super) use crate::self_update_support::write_crate;
use crate::{
    self_update_support::install_cached_binary,
    temp::{git_command, run_git},
};

pub(super) struct TestGitRunner;

impl SelfUpdateRunner for TestGitRunner {
    fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = git_command(root, &[]);
        command
            .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-C"])
            .arg(root)
            .args(args);
        execute_command(&mut command, Duration::from_secs(30)).map_err(|err| format!("{err:?}"))
    }

    fn build_release(&self, root: &Path) -> Result<CommandOutput, String> {
        SystemSelfUpdateRunner {
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(120),
        }
        .build_release(root)
    }

    fn verify_binary(&self, binary: &Path) -> Result<(), String> {
        SystemSelfUpdateRunner {
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(120),
        }
        .verify_binary(binary)
    }

    fn validate_config(&self, binary: &Path, config_dir: &Path) -> Result<(), String> {
        SystemSelfUpdateRunner {
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(120),
        }
        .validate_config(binary, config_dir)
    }
}

pub(super) fn remote_arg(path: &Path) -> Result<String, Box<dyn Error>> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "non-UTF-8 temp path".into())
}

pub(super) fn git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let _ = run_git(dir, args)?;
    Ok(())
}

pub(super) fn git_stdout(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    run_git(dir, args)
}

pub(super) fn build_initial_binary(dir: &Path) -> Result<(), Box<dyn Error>> {
    static INITIAL_BINARY: OnceLock<Result<Vec<u8>, String>> = OnceLock::new();
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    install_cached_binary(
        &INITIAL_BINARY,
        &cargo,
        dir,
        "self-update-seed",
        "println!(\"agent-supervisor 1.0.0\");",
    )
}
