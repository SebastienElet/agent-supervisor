use std::{fs, path::Path, process::Command, time::Duration};

use crate::{
    command::{CommandOutput, RunnerError, execute_command},
    git::git_command_in,
};

const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DETAIL_CHARS: usize = 300;

pub trait SelfUpdateRunner {
    /// Executes a Git command inside `root`.
    ///
    /// # Errors
    /// Returns an execution error description if the process cannot be spawned, times out, or
    /// produces invalid output.
    fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String>;

    /// Rebuilds the release binary inside `root`.
    ///
    /// # Errors
    /// Returns an execution error description if Cargo cannot be spawned, times out, or produces
    /// invalid output.
    fn build_release(&self, root: &Path) -> Result<CommandOutput, String>;

    /// Verifies that the built executable exists, is owner-executable, and responds to `--version`.
    ///
    /// # Errors
    /// Returns a diagnostic describing why the executable is unusable.
    fn verify_binary(&self, binary: &Path) -> Result<(), String>;

    /// Validates the installed configuration directory using the rebuilt executable.
    ///
    /// # Errors
    /// Returns a diagnostic describing why the rebuilt executable rejected the configuration.
    fn validate_config(&self, binary: &Path, config_dir: &Path) -> Result<(), String>;
}

#[derive(Debug, Clone, Copy)]
pub struct SystemSelfUpdateRunner {
    pub git_timeout: Duration,
    pub build_timeout: Duration,
}

impl SelfUpdateRunner for SystemSelfUpdateRunner {
    fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = git_command_in(root, args);
        run_bounded(&mut command, "git", self.git_timeout)
    }

    fn build_release(&self, root: &Path) -> Result<CommandOutput, String> {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut command = Command::new(cargo);
        command
            .current_dir(root)
            .env_remove("CARGO_TARGET_DIR")
            .args(["build", "--release", "--locked"]);
        run_bounded(&mut command, "cargo build", self.build_timeout)
    }

    fn verify_binary(&self, binary: &Path) -> Result<(), String> {
        let metadata = fs::symlink_metadata(binary)
            .map_err(|error| format!("rebuilt binary unavailable: {error}"))?;
        if !metadata.is_file() {
            return Err("rebuilt binary is not a regular file".to_owned());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if metadata.permissions().mode() & 0o100 == 0 {
                return Err("rebuilt binary is missing owner execute permission".to_owned());
            }
        }
        let mut command = Command::new(binary);
        command.arg("--version");
        let output = run_bounded(&mut command, "rebuilt binary --version", VERIFY_TIMEOUT)?;
        if output.exit_code != Some(0) {
            let reason = summarize_output(&output);
            return Err(if reason.is_empty() {
                format!(
                    "rebuilt binary --version exited with status {:?}",
                    output.exit_code
                )
            } else {
                format!("rebuilt binary --version failed: {reason}")
            });
        }
        if output.stdout.trim().is_empty() {
            return Err("rebuilt binary --version produced empty output".to_owned());
        }
        Ok(())
    }

    fn validate_config(&self, binary: &Path, config_dir: &Path) -> Result<(), String> {
        let mut command = Command::new(binary);
        command.arg("validate").arg("--config-dir").arg(config_dir);
        let output = run_bounded(&mut command, "rebuilt binary validate", VERIFY_TIMEOUT)?;
        if output.exit_code != Some(0) {
            let reason = summarize_output(&output);
            return Err(if reason.is_empty() {
                format!(
                    "rebuilt binary validate exited with status {:?}",
                    output.exit_code
                )
            } else {
                reason
            });
        }
        Ok(())
    }
}

fn run_bounded(
    command: &mut Command,
    label: &str,
    timeout: Duration,
) -> Result<CommandOutput, String> {
    execute_command(command, timeout).map_err(|error| match error {
        RunnerError::SpawnFailed(message) => format!("failed to execute {label}: {message}"),
        RunnerError::TimedOut { timeout_ms } => {
            format!("{label} timed out after {timeout_ms} ms")
        }
        RunnerError::OutputTooLarge { limit_bytes } => {
            format!("{label} output exceeded {limit_bytes} bytes")
        }
        RunnerError::InvalidUtf8 => format!("{label} output was not valid UTF-8"),
        RunnerError::Io(message) => format!("failed while reading {label} output: {message}"),
    })
}

#[must_use]
pub fn summarize_output(output: &CommandOutput) -> String {
    let raw = if output.stderr.trim().is_empty() {
        output.stdout.trim()
    } else {
        output.stderr.trim()
    };
    let line = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| line.starts_with("error"))
        .or_else(|| {
            raw.lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
        })
        .unwrap_or_default();
    let cleaned: String = line
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(MAX_DETAIL_CHARS)
        .collect();
    cleaned.trim().to_owned()
}
