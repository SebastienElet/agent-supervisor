use std::time::Duration;

use agent_supervisor_process::command::{
    JsonCommandRunner, SystemJsonCommandRunner, TextCommandRunner,
};
use serde_json::Value;

use super::error;
use crate::run::RunError;

pub trait DispatchCommand {
    /// # Errors
    /// Returns execution, timeout, output or JSON errors without retrying mutations.
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError>;

    /// # Errors
    /// Returns execution, timeout, or output errors without retrying mutations.
    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError>;
}

pub struct SystemDispatchCommand {
    pub timeout: Duration,
}

impl DispatchCommand for SystemDispatchCommand {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        SystemJsonCommandRunner {
            timeout: self.timeout,
        }
        .run(program, args)
        .map_err(error)
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        SystemJsonCommandRunner {
            timeout: self.timeout,
        }
        .run_text(program, args)
        .map_err(error)
    }
}

pub struct CommandRunnerBridge<'a>(pub &'a dyn DispatchCommand);

impl JsonCommandRunner for CommandRunnerBridge<'_> {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        self.0.run(program, args).map_err(|err| {
            if let RunError::WakeupDispatch { message } = err {
                message
            } else {
                err.to_string()
            }
        })
    }
}

impl TextCommandRunner for CommandRunnerBridge<'_> {
    fn run_text(&self, program: &str, args: &[String]) -> Result<String, String> {
        self.0.run_text(program, args).map_err(|err| {
            if let RunError::WakeupDispatch { message } = err {
                message
            } else {
                err.to_string()
            }
        })
    }
}
