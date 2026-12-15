use std::{
    error::Error,
    ffi::OsString,
    fmt,
    io::{self, Read},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use super::{GuardWindow, Provider};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const GUARD_MIN_REMAINING_ARG: &str = "10";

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

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed(message) => write!(f, "failed to execute codexbar: {message}"),
            Self::TimedOut { timeout_ms } => {
                write!(f, "codexbar timed out after {timeout_ms} ms")
            }
            Self::OutputTooLarge { limit_bytes } => {
                write!(f, "codexbar output exceeded {limit_bytes} bytes")
            }
            Self::InvalidUtf8 => f.write_str("codexbar output was not valid UTF-8"),
            Self::Io(message) => write!(f, "failed while reading codexbar output: {message}"),
        }
    }
}

impl Error for RunnerError {}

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
        let mut child = Command::new(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| RunnerError::SpawnFailed(err.to_string()))?;

        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| RunnerError::Io("child stdout pipe unavailable".to_owned()))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| RunnerError::Io("child stderr pipe unavailable".to_owned()))?;

        let stdout_rx = spawn_bounded_reader(stdout_pipe, MAX_OUTPUT_BYTES);
        let stderr_rx = spawn_bounded_reader(stderr_pipe, MAX_OUTPUT_BYTES);

        let deadline = Instant::now() + self.timeout;
        let timeout_ms = u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX);

        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(RunnerError::TimedOut { timeout_ms });
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    thread::sleep(remaining.min(POLL_INTERVAL));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RunnerError::Io(err.to_string()));
                }
            }
        };

        let stdout_bytes = receive_bounded(&stdout_rx, deadline, timeout_ms)?;
        let stderr_bytes = receive_bounded(&stderr_rx, deadline, timeout_ms)?;

        let stdout = String::from_utf8(stdout_bytes).map_err(|_| RunnerError::InvalidUtf8)?;
        let stderr = String::from_utf8(stderr_bytes).map_err(|_| RunnerError::InvalidUtf8)?;

        Ok(CommandOutput {
            exit_code: status.code(),
            stdout,
            stderr,
        })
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

enum ReadOutcome {
    Bytes(Vec<u8>),
    TooLarge,
    Io(String),
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
    limit: usize,
) -> mpsc::Receiver<ReadOutcome> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let cap = u64::try_from(limit.saturating_add(1)).unwrap_or(u64::MAX);
        let outcome = match reader.by_ref().take(cap).read_to_end(&mut buffer) {
            Ok(_) if buffer.len() > limit => ReadOutcome::TooLarge,
            Ok(_) => ReadOutcome::Bytes(buffer),
            Err(err) => ReadOutcome::Io(err.to_string()),
        };
        let _ = tx.send(outcome);
    });
    rx
}

fn receive_bounded(
    rx: &mpsc::Receiver<ReadOutcome>,
    deadline: Instant,
    timeout_ms: u64,
) -> Result<Vec<u8>, RunnerError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(ReadOutcome::Bytes(bytes)) => Ok(bytes),
        Ok(ReadOutcome::TooLarge) => Err(RunnerError::OutputTooLarge {
            limit_bytes: MAX_OUTPUT_BYTES,
        }),
        Ok(ReadOutcome::Io(message)) => Err(RunnerError::Io(message)),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(RunnerError::TimedOut { timeout_ms }),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(RunnerError::Io(
            io::Error::new(io::ErrorKind::BrokenPipe, "reader thread exited").to_string(),
        )),
    }
}
