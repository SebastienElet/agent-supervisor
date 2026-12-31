use std::{error::Error, fmt, path::Path, process::Command, time::Duration};

use serde_json::Value;

use super::{CommandOptions, ProcessError, duration_to_ms, execute_command_raw};

const LONG_LOCAL_OPERATION_TIMEOUT: Duration = Duration::from_secs(600);
const HC_INTERACTIVE_OPERATION_TIMEOUT: Duration = Duration::from_secs(20);

fn program_name(program: &str) -> &str {
    Path::new(program)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or(program)
}

fn is_hc_interactive_operation(program: &str, args: &[String]) -> bool {
    program_name(program) == "hc"
        && args
            .first()
            .is_some_and(|cmd| matches!(cmd.as_str(), "wait" | "send"))
}

fn is_long_local_operation(program: &str, args: &[String]) -> bool {
    match program_name(program) {
        "git" => {
            let mut rest = args;
            loop {
                match rest {
                    [flag, _, tail @ ..] if matches!(flag.as_str(), "-C" | "-c") => rest = tail,
                    [flag, tail @ ..] if flag == "--no-optional-locks" => rest = tail,
                    _ => break,
                }
            }
            match rest {
                [cmd, sub, ..] if cmd == "worktree" => matches!(sub.as_str(), "add" | "remove"),
                [cmd, ..] => matches!(cmd.as_str(), "checkout" | "switch" | "clone" | "merge"),
                [] => false,
            }
        }
        "herdr" => matches!(
            args,
            [cmd, sub, ..]
                if cmd == "worktree" && matches!(sub.as_str(), "create" | "open" | "remove")
        ),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    SpawnFailed(String),
    TimedOut { timeout_ms: u64 },
    OutputTooLarge { limit_bytes: usize },
    InvalidUtf8,
    Io(String),
}

impl RunnerError {
    #[must_use]
    pub const fn as_code(&self) -> &'static str {
        match self {
            Self::TimedOut { .. } => "command_timeout",
            Self::OutputTooLarge { .. } => "command_output_too_large",
            Self::InvalidUtf8 => "command_invalid_utf8",
            Self::SpawnFailed(_) | Self::Io(_) => "command_unavailable",
        }
    }
}

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed(message) => write!(f, "failed to execute command: {message}"),
            Self::TimedOut { timeout_ms } => {
                write!(f, "command timed out after {timeout_ms} ms")
            }
            Self::OutputTooLarge { limit_bytes } => {
                write!(f, "command output exceeded {limit_bytes} bytes")
            }
            Self::InvalidUtf8 => f.write_str("command output was not valid UTF-8"),
            Self::Io(message) => write!(f, "failed while reading command output: {message}"),
        }
    }
}

impl Error for RunnerError {}

/// Executes `command` with null stdin, bounded stdout/stderr pipes, and a hard timeout.
///
/// # Errors
/// Returns [`RunnerError`] if spawning fails, the timeout elapses, output exceeds limits, or
/// output is not valid UTF-8.
pub fn execute_command(
    command: &mut Command,
    timeout: Duration,
) -> Result<CommandOutput, RunnerError> {
    let raw =
        execute_command_raw(command, None, CommandOptions::new(timeout)).map_err(
            |err| match err {
                ProcessError::SpawnFailed(source) => RunnerError::SpawnFailed(source.to_string()),
                ProcessError::TimedOut { timeout } => RunnerError::TimedOut {
                    timeout_ms: duration_to_ms(timeout),
                },
                ProcessError::OutputTooLarge { limit_bytes } => {
                    RunnerError::OutputTooLarge { limit_bytes }
                }
                ProcessError::StdinWrite(source) | ProcessError::Io(source) => {
                    RunnerError::Io(source.to_string())
                }
            },
        )?;

    let stdout = String::from_utf8(raw.stdout).map_err(|_| RunnerError::InvalidUtf8)?;
    let stderr = String::from_utf8(raw.stderr).map_err(|_| RunnerError::InvalidUtf8)?;

    Ok(CommandOutput {
        exit_code: raw.exit_code,
        stdout,
        stderr,
    })
}

pub trait JsonCommandRunner {
    /// Executes an external CLI command and parses its JSON output.
    ///
    /// # Errors
    /// Returns execution, timeout, output, JSON, or API error diagnostics without retrying.
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String>;
}

pub trait TextCommandRunner {
    /// Executes an external CLI command and returns its trimmed UTF-8 stdout.
    ///
    /// # Errors
    /// Returns execution, timeout, output, or non-zero exit diagnostics without retrying.
    fn run_text(&self, program: &str, args: &[String]) -> Result<String, String>;
}

pub trait CommandRunner: JsonCommandRunner + TextCommandRunner {}

impl<T: JsonCommandRunner + TextCommandRunner + ?Sized> CommandRunner for T {}

#[derive(Debug, Clone, Copy)]
pub struct SystemJsonCommandRunner {
    pub timeout: Duration,
}

impl SystemJsonCommandRunner {
    pub(super) fn effective_timeout(&self, program: &str, args: &[String]) -> Duration {
        if is_long_local_operation(program, args) {
            self.timeout.max(LONG_LOCAL_OPERATION_TIMEOUT)
        } else if is_hc_interactive_operation(program, args) {
            self.timeout.max(HC_INTERACTIVE_OPERATION_TIMEOUT)
        } else {
            self.timeout
        }
    }

    fn execute_checked(&self, program: &str, args: &[String]) -> Result<CommandOutput, String> {
        self.execute_program(Path::new(program), program, args)
    }

    pub(super) fn execute_program(
        &self,
        executable: &Path,
        program: &str,
        args: &[String],
    ) -> Result<CommandOutput, String> {
        let output = execute_command(
            Command::new(executable).args(args),
            self.effective_timeout(program, args),
        )
        .map_err(|failure| format!("{program} execution failed: {failure:?}"))?;
        if output.exit_code != Some(0) {
            if program_name(program) == "herdr"
                && args.first().is_some_and(|arg| arg == "worktree")
                && args.get(1).is_some_and(|arg| arg == "create")
                && let Ok(response) = serde_json::from_str::<Value>(&output.stdout)
                && response.pointer("/error/code").and_then(Value::as_str)
                    == Some("worktree_create_failed")
                && let Some(message) = response.pointer("/error/message").and_then(Value::as_str)
            {
                return Err(format!("worktree_create_failed: {message}"));
            }
            let detail = if program_name(program) == "herdr-app"
                && output.stderr.trim().is_empty()
                && !output.stdout.trim().is_empty()
            {
                output.stdout.trim()
            } else {
                output.stderr.as_str()
            };
            return Err(format!("{program} rejected operation: {detail}"));
        }
        Ok(output)
    }
}

impl TextCommandRunner for SystemJsonCommandRunner {
    fn run_text(&self, program: &str, args: &[String]) -> Result<String, String> {
        let output = self.execute_checked(program, args)?;
        Ok(output.stdout.trim().to_owned())
    }
}

impl JsonCommandRunner for SystemJsonCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        let output = self.execute_checked(program, args)?;
        let result: Value = serde_json::from_str(&output.stdout)
            .map_err(|failure| format!("invalid {program} response: {failure}"))?;
        if result.get("error").is_some_and(|value| !value.is_null()) {
            return Err(format!("{program} returned an API error"));
        }
        Ok(result)
    }
}
