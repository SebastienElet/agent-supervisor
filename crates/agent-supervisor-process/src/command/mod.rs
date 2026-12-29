mod process_group;
mod runner;
mod streams;

use std::{
    error::Error,
    fmt,
    io::{self, ErrorKind},
    process::{Command, Stdio},
    sync::{Arc, atomic::AtomicBool, mpsc::TryRecvError},
    thread,
    time::{Duration, Instant},
};

use process_group::{configure_process_group, kill_and_reap, terminate_process_group};
pub use runner::{
    CommandOutput, CommandRunner, JsonCommandRunner, RunnerError, SystemJsonCommandRunner,
    TextCommandRunner, execute_command,
};
use streams::{
    attach_stdin, attach_stream, overflow_limit, receive_stdin, receive_stream, stdio_for_policy,
};

pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const DEFAULT_MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPolicy {
    Discard,
    Truncate { max_bytes: usize },
    Reject { max_bytes: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandOptions {
    pub timeout: Duration,
    pub stdout: StreamPolicy,
    pub stderr: StreamPolicy,
    pub poll_interval: Duration,
}

impl CommandOptions {
    #[must_use]
    pub const fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            stdout: StreamPolicy::Reject {
                max_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            },
            stderr: StreamPolicy::Reject {
                max_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            },
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }

    #[must_use]
    pub const fn with_stdout(mut self, policy: StreamPolicy) -> Self {
        self.stdout = policy;
        self
    }

    #[must_use]
    pub const fn with_stderr(mut self, policy: StreamPolicy) -> Self {
        self.stderr = policy;
        self
    }

    #[must_use]
    pub(crate) const fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawCommandOutput {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug)]
pub enum ProcessError {
    SpawnFailed(io::Error),
    TimedOut { timeout: Duration },
    OutputTooLarge { limit_bytes: usize },
    StdinWrite(io::Error),
    Io(io::Error),
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed(err) => write!(f, "failed to execute command: {err}"),
            Self::TimedOut { timeout } => {
                write!(f, "command timed out after {} ms", duration_to_ms(*timeout))
            }
            Self::OutputTooLarge { limit_bytes } => {
                write!(f, "command output exceeded {limit_bytes} bytes")
            }
            Self::StdinWrite(err) => write!(f, "failed to write command stdin: {err}"),
            Self::Io(err) => write!(f, "failed while reading command output: {err}"),
        }
    }
}

impl Error for ProcessError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::SpawnFailed(err) | Self::StdinWrite(err) | Self::Io(err) => Some(err),
            Self::TimedOut { .. } | Self::OutputTooLarge { .. } => None,
        }
    }
}

/// Executes `command` with optional stdin, configurable bounded stdout/stderr policies, and a hard
/// timeout, returning raw output bytes.
///
/// # Errors
/// Returns [`ProcessError`] if spawning fails, stdin writing fails, the timeout elapses, a
/// rejected output stream exceeds its byte limit, or reading fails.
pub fn execute_command_raw(
    command: &mut Command,
    stdin: Option<&[u8]>,
    options: CommandOptions,
) -> Result<RawCommandOutput, ProcessError> {
    let deadline = Instant::now().checked_add(options.timeout).ok_or_else(|| {
        ProcessError::Io(io::Error::new(
            ErrorKind::InvalidInput,
            "timeout exceeds clock range",
        ))
    })?;

    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(stdio_for_policy(options.stdout))
        .stderr(stdio_for_policy(options.stderr));
    configure_process_group(command);

    let mut child = command.spawn().map_err(ProcessError::SpawnFailed)?;
    let pgid = child.id();

    let stdout_overflowed = Arc::new(AtomicBool::new(false));
    let stderr_overflowed = Arc::new(AtomicBool::new(false));

    let stdout_pipe = child.stdout.take();
    let stdout_rx = attach_stream(
        &mut child,
        stdout_pipe,
        options.stdout,
        &stdout_overflowed,
        "child stdout pipe unavailable",
    )?;
    let stderr_pipe = child.stderr.take();
    let stderr_rx = attach_stream(
        &mut child,
        stderr_pipe,
        options.stderr,
        &stderr_overflowed,
        "child stderr pipe unavailable",
    )?;
    let mut stdin_rx = attach_stdin(&mut child, stdin)?;

    let poll_interval = options.poll_interval.max(Duration::from_millis(1));
    let status = loop {
        if let Some(limit_bytes) = overflow_limit(options.stdout, &stdout_overflowed)
            .or_else(|| overflow_limit(options.stderr, &stderr_overflowed))
        {
            kill_and_reap(&mut child);
            return Err(ProcessError::OutputTooLarge { limit_bytes });
        }
        if let Some(rx) = &stdin_rx {
            match rx.try_recv() {
                Ok(Ok(())) => stdin_rx = None,
                Ok(Err(err)) => {
                    kill_and_reap(&mut child);
                    return Err(ProcessError::StdinWrite(err));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    kill_and_reap(&mut child);
                    return Err(ProcessError::Io(io::Error::new(
                        ErrorKind::BrokenPipe,
                        "stdin writer thread disconnected",
                    )));
                }
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_and_reap(&mut child);
                    return Err(ProcessError::TimedOut {
                        timeout: options.timeout,
                    });
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(remaining.min(poll_interval));
            }
            Err(err) => {
                kill_and_reap(&mut child);
                return Err(ProcessError::Io(err));
            }
        }
    };

    if let Some(rx) = stdin_rx {
        receive_stdin(&rx, deadline, options.timeout)
            .inspect_err(|_| terminate_process_group(pgid))?;
    }

    let stdout = match stdout_rx {
        Some(rx) => receive_stream(&rx, deadline, options.timeout)
            .inspect_err(|_| terminate_process_group(pgid))?,
        None => Vec::new(),
    };
    let stderr = match stderr_rx {
        Some(rx) => receive_stream(&rx, deadline, options.timeout)
            .inspect_err(|_| terminate_process_group(pgid))?,
        None => Vec::new(),
    };

    Ok(RawCommandOutput {
        exit_code: status.code(),
        stdout,
        stderr,
    })
}

pub(super) fn duration_to_ms(timeout: Duration) -> u64 {
    u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
