use std::{
    collections::BTreeMap,
    io::Read,
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use super::{LinearError, LinearRequest, LinearResponse, LinearTransport};

const OUTPUT_LIMIT: u64 = 8 * 1024 * 1024;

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

fn read_pipe(reader: impl Read + Send + 'static) -> Receiver<Result<String, LinearError>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = reader
            .take(OUTPUT_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| LinearError(format!("failed to read Linear output: {error}")))
            .and_then(|_| {
                if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > OUTPUT_LIMIT {
                    return Err(LinearError("Linear output exceeded 8 MiB".to_owned()));
                }
                String::from_utf8(bytes)
                    .map_err(|_| LinearError("Linear output is not UTF-8".to_owned()))
            });
        let _ = sender.send(result);
    });
    receiver
}

fn wait(child: &mut Child, deadline: Instant) -> Result<ExitStatus, LinearError> {
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| LinearError(format!("failed to wait for Linear CLI: {error}")))?
        {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(LinearError("Linear CLI timed out".to_owned()));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn receive(
    receiver: &Receiver<Result<String, LinearError>>,
    deadline: Instant,
) -> Result<String, LinearError> {
    receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| LinearError("Linear CLI output did not complete before timeout".to_owned()))?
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
            .env("LINEAR_IGNORE_ENV_FILE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(workspace) = &request.workspace {
            command.args(["--workspace", workspace]);
        }
        let mut child = command
            .spawn()
            .map_err(|error| LinearError(format!("failed to execute Linear CLI: {error}")))?;
        let outcome = (|| {
            let deadline = Instant::now()
                .checked_add(self.timeout)
                .ok_or_else(|| LinearError("Linear CLI timeout overflow".to_owned()))?;
            let stdout = read_pipe(
                child
                    .stdout
                    .take()
                    .ok_or_else(|| LinearError("missing Linear stdout".to_owned()))?,
            );
            let stderr = read_pipe(
                child
                    .stderr
                    .take()
                    .ok_or_else(|| LinearError("missing Linear stderr".to_owned()))?,
            );
            let status = wait(&mut child, deadline)?;
            let output = receive(&stdout, deadline)?;
            let error_output = receive(&stderr, deadline)?;
            let parsed = serde_json::from_str::<serde_json::Value>(&output);
            if status.success()
                || parsed.as_ref().is_ok_and(|value| {
                    value
                        .get("errors")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|errors| !errors.is_empty())
                })
            {
                let _ = parsed
                    .map_err(|_| LinearError("Linear CLI returned malformed JSON".to_owned()))?;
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
                status.code()
            )))
        })();
        if outcome.is_err() {
            let _ = child.kill();
            child
                .wait()
                .map_err(|error| LinearError(format!("failed to reap Linear CLI: {error}")))?;
        }
        outcome
    }
}
