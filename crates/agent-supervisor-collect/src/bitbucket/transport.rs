use std::{path::PathBuf, process::Command, time::Duration};

use agent_supervisor_process::command::{
    CommandOptions, ProcessError, StreamPolicy, execute_command_raw,
};

use super::BitbucketError;

const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

pub trait BktTransport {
    /// # Errors
    /// Returns an error when the read-only request fails or does not finish within its timeout.
    fn get(&self, path: &str) -> Result<String, BitbucketError>;
}

#[derive(Debug, Clone)]
pub struct BktCliTransport {
    binary: PathBuf,
    timeout: Duration,
    context: Option<String>,
}

impl BktCliTransport {
    #[must_use]
    pub fn new(timeout: Duration, context: Option<String>) -> Self {
        Self {
            binary: PathBuf::from("bkt"),
            timeout,
            context,
        }
    }

    #[must_use]
    pub const fn with_binary(binary: PathBuf, timeout: Duration, context: Option<String>) -> Self {
        Self {
            binary,
            timeout,
            context,
        }
    }
}

impl BktTransport for BktCliTransport {
    fn get(&self, path: &str) -> Result<String, BitbucketError> {
        let mut command = Command::new(&self.binary);
        command.args(["api", path, "--method", "GET"]);
        if let Some(context) = &self.context {
            command.args(["--context", context]);
        }
        let options = CommandOptions::new(self.timeout)
            .with_stdout(StreamPolicy::Reject {
                max_bytes: MAX_OUTPUT_BYTES,
            })
            .with_stderr(StreamPolicy::Reject {
                max_bytes: MAX_OUTPUT_BYTES,
            });
        let output = execute_command_raw(&mut command, None, options).map_err(|err| {
            BitbucketError::Transport(match err {
                ProcessError::TimedOut { .. } => "request timed out".to_owned(),
                ProcessError::OutputTooLarge { .. } => "command output exceeds 16 MiB".to_owned(),
                ProcessError::SpawnFailed(source)
                | ProcessError::StdinWrite(source)
                | ProcessError::Io(source) => source.to_string(),
            })
        })?;
        if output.exit_code != Some(0) {
            return Err(BitbucketError::Transport(format!(
                "bkt exited with status {:?}",
                output.exit_code
            )));
        }
        String::from_utf8(output.stdout)
            .map_err(|_| BitbucketError::Transport("stdout is not UTF-8".to_owned()))
    }
}
