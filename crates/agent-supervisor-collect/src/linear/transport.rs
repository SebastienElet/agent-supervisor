use std::{collections::BTreeMap, path::PathBuf, process::Command, time::Duration};

use agent_supervisor_process::command::{
    CommandOptions, ProcessError, StreamPolicy, execute_command_raw,
};

use super::{LinearError, LinearRequest, LinearResponse, LinearTransport};

const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct LinearCliTransport {
    binary: PathBuf,
    timeout: Duration,
}

impl LinearCliTransport {
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self::with_binary(PathBuf::from("linear"), timeout)
    }

    #[must_use]
    pub const fn with_binary(binary: PathBuf, timeout: Duration) -> Self {
        Self { binary, timeout }
    }
}

impl LinearTransport for LinearCliTransport {
    fn execute(&self, request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        if self.timeout.is_zero() {
            return Err(LinearError(
                "Linear CLI timeout must be greater than zero".to_owned(),
            ));
        }
        let mut command = Command::new(&self.binary);
        command
            .args([
                "api",
                &request.query,
                "--variables-json",
                &request.variables.to_string(),
                "--no-input",
            ])
            .env("LINEAR_IGNORE_ENV_FILE", "1");
        if let Some(workspace) = &request.workspace {
            command.args(["--workspace", workspace]);
        }
        let options = CommandOptions::new(self.timeout)
            .with_stdout(StreamPolicy::Reject {
                max_bytes: OUTPUT_LIMIT,
            })
            .with_stderr(StreamPolicy::Reject {
                max_bytes: OUTPUT_LIMIT,
            });
        let raw = execute_command_raw(&mut command, None, options).map_err(|err| match err {
            ProcessError::SpawnFailed(error) => {
                LinearError(format!("failed to execute Linear CLI: {error}"))
            }
            ProcessError::TimedOut { .. } => LinearError("Linear CLI timed out".to_owned()),
            ProcessError::OutputTooLarge { .. } => {
                LinearError("Linear output exceeded 8 MiB".to_owned())
            }
            ProcessError::StdinWrite(error) | ProcessError::Io(error) => {
                LinearError(format!("failed to read Linear output: {error}"))
            }
        })?;
        let output = String::from_utf8(raw.stdout)
            .map_err(|_| LinearError("Linear output is not UTF-8".to_owned()))?;
        let error_output = String::from_utf8(raw.stderr)
            .map_err(|_| LinearError("Linear output is not UTF-8".to_owned()))?;
        let parsed = serde_json::from_str::<serde_json::Value>(&output);
        if raw.exit_code == Some(0)
            || parsed.as_ref().is_ok_and(|value| {
                value
                    .get("errors")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|errors| !errors.is_empty())
            })
        {
            let _ =
                parsed.map_err(|_| LinearError("Linear CLI returned malformed JSON".to_owned()))?;
            return Ok(LinearResponse {
                status_code: 200,
                headers: BTreeMap::new(),
                body: output,
            });
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&error_output)
            && value
                .get("errors")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|errors| {
                    errors.iter().any(|error| {
                        error
                            .pointer("/extensions/code")
                            .and_then(serde_json::Value::as_str)
                            == Some("RATELIMITED")
                    })
                })
        {
            return Ok(LinearResponse {
                status_code: 429,
                headers: BTreeMap::new(),
                body: error_output,
            });
        }
        Err(LinearError(format!(
            "Linear CLI failed (exit {:?}); authenticate locally with `linear auth login` for exit 4",
            raw.exit_code
        )))
    }
}
