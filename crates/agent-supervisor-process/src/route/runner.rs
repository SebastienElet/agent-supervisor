use std::{ffi::OsString, process::Command, time::Duration};

use crate::command::execute_command;

pub use crate::command::{CommandOutput, RunnerError};

use super::{GuardWindow, Provider};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const GUARD_MIN_REMAINING_ARG: &str = "10";

pub trait CodexbarRunner {
    /// Runs `codexbar usage --provider <provider> --json`.
    ///
    /// # Errors
    /// Returns [`RunnerError`] if execution fails, times out, or produces unreadable output.
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError>;

    /// Runs `codexbar guard --provider <provider> --window <window> --min-remaining 10 --json`
    /// without `--fail-open`.
    ///
    /// # Errors
    /// Returns [`RunnerError`] if execution fails, times out, or produces unreadable output.
    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError>;
}

#[derive(Debug, Clone)]
pub struct SystemCodexbarRunner {
    program: OsString,
    timeout: Duration,
}

impl Default for SystemCodexbarRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemCodexbarRunner {
    #[must_use]
    pub fn new() -> Self {
        Self {
            program: OsString::from("codexbar"),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    #[must_use]
    pub fn with_program(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn execute(&self, args: &[&str]) -> Result<CommandOutput, RunnerError> {
        execute_command(Command::new(&self.program).args(args), self.timeout)
    }
}

impl CodexbarRunner for SystemCodexbarRunner {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        self.execute(&["usage", "--provider", provider.as_str(), "--json"])
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        self.execute(&[
            "guard",
            "--provider",
            provider.as_str(),
            "--window",
            window.as_str(),
            "--min-remaining",
            GUARD_MIN_REMAINING_ARG,
            "--json",
        ])
    }
}
