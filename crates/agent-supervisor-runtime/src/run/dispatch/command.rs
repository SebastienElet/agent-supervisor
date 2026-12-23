use std::time::Duration;

use agent_supervisor_process::command::{JsonCommandRunner, SystemJsonCommandRunner};
use serde_json::Value;

use super::error;
use crate::run::RunError;

pub trait DispatchCommand {
    /// # Errors
    /// Returns execution, timeout, output or JSON errors without retrying mutations.
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError>;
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
}

pub(super) fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}
