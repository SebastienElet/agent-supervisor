use std::{process::Command, time::Duration};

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
        let output = crate::route::execute_command(Command::new(program).args(args), self.timeout)
            .map_err(|failure| error(format!("{program} execution failed: {failure:?}")))?;
        if output.exit_code != Some(0) {
            return Err(error(format!(
                "{program} rejected operation: {}",
                output.stderr
            )));
        }
        if program == "git" || program == "gh" && args.first().is_some_and(|arg| arg == "run") {
            return Ok(Value::String(output.stdout.trim().to_owned()));
        }
        let result: Value = serde_json::from_str(&output.stdout)
            .map_err(|failure| error(format!("invalid {program} response: {failure}")))?;
        if result.get("error").is_some_and(|value| !value.is_null()) {
            return Err(error(format!("{program} returned an API error")));
        }
        Ok(result)
    }
}

pub(super) fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}
