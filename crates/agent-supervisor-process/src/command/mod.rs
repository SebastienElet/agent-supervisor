mod process_group;
mod runner;

use std::{
    error::Error,
    fmt,
    io::{self, ErrorKind, Read, Write},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use process_group::{configure_process_group, kill_and_reap, terminate_process_group};
pub use runner::{
    CommandOutput, CommandRunner, JsonCommandRunner, RunnerError, SystemJsonCommandRunner,
    TextCommandRunner, execute_command,
};

pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(10);
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 8 * 1024;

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
    pub const fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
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

enum ReadOutcome {
    Bytes(Vec<u8>),
    TooLarge { limit_bytes: usize },
    Io(io::Error),
}

fn stdio_for_policy(policy: StreamPolicy) -> Stdio {
    match policy {
        StreamPolicy::Discard => Stdio::null(),
        StreamPolicy::Truncate { .. } | StreamPolicy::Reject { .. } => Stdio::piped(),
    }
}

fn overflow_limit(policy: StreamPolicy, overflowed: &AtomicBool) -> Option<usize> {
    match policy {
        StreamPolicy::Reject { max_bytes } if overflowed.load(Ordering::Acquire) => Some(max_bytes),
        StreamPolicy::Discard | StreamPolicy::Truncate { .. } | StreamPolicy::Reject { .. } => None,
    }
}

fn attach_stream<R: Read + Send + 'static>(
    child: &mut Child,
    pipe: Option<R>,
    policy: StreamPolicy,
    overflowed: &Arc<AtomicBool>,
    missing_message: &'static str,
) -> Result<Option<mpsc::Receiver<ReadOutcome>>, ProcessError> {
    if matches!(policy, StreamPolicy::Discard) {
        return Ok(None);
    }
    let Some(reader) = pipe else {
        kill_and_reap(child);
        return Err(ProcessError::Io(io::Error::other(missing_message)));
    };
    Ok(Some(spawn_bounded_reader(
        reader,
        policy,
        Arc::clone(overflowed),
    )))
}

fn attach_stdin(
    child: &mut Child,
    stdin: Option<&[u8]>,
) -> Result<Option<mpsc::Receiver<io::Result<()>>>, ProcessError> {
    let Some(payload) = stdin else {
        return Ok(None);
    };
    let Some(mut pipe) = child.stdin.take() else {
        kill_and_reap(child);
        return Err(ProcessError::Io(io::Error::other(
            "child stdin pipe unavailable",
        )));
    };
    let input = payload.to_vec();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = match pipe.write_all(&input) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
            Err(err) => Err(err),
        };
        drop(pipe);
        let _ = tx.send(result);
    });
    Ok(Some(rx))
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
    policy: StreamPolicy,
    overflowed: Arc<AtomicBool>,
) -> mpsc::Receiver<ReadOutcome> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let outcome = read_bounded(&mut reader, policy, &overflowed);
        let _ = tx.send(outcome);
    });
    rx
}

fn read_bounded<R: Read>(
    reader: &mut R,
    policy: StreamPolicy,
    overflowed: &AtomicBool,
) -> ReadOutcome {
    let (limit, reject_on_overflow) = match policy {
        StreamPolicy::Discard => return ReadOutcome::Bytes(Vec::new()),
        StreamPolicy::Truncate { max_bytes } => (max_bytes, false),
        StreamPolicy::Reject { max_bytes } => (max_bytes, true),
    };
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; READ_CHUNK_BYTES];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return ReadOutcome::Bytes(bytes),
            Ok(count) => {
                let Some(slice) = chunk.get(..count) else {
                    return ReadOutcome::Bytes(bytes);
                };
                let remaining = limit.saturating_sub(bytes.len());
                if slice.len() > remaining {
                    if reject_on_overflow {
                        overflowed.store(true, Ordering::Release);
                        return ReadOutcome::TooLarge { limit_bytes: limit };
                    }
                    if let Some(prefix) = slice.get(..remaining) {
                        bytes.extend_from_slice(prefix);
                    }
                } else {
                    bytes.extend_from_slice(slice);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return ReadOutcome::Io(err),
        }
    }
}

fn receive_stdin(
    rx: &mpsc::Receiver<io::Result<()>>,
    deadline: Instant,
    timeout: Duration,
) -> Result<(), ProcessError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(ProcessError::StdinWrite(err)),
        Err(RecvTimeoutError::Timeout) => Err(ProcessError::TimedOut { timeout }),
        Err(RecvTimeoutError::Disconnected) => Err(ProcessError::Io(io::Error::new(
            ErrorKind::BrokenPipe,
            "stdin writer thread disconnected",
        ))),
    }
}

fn receive_stream(
    rx: &mpsc::Receiver<ReadOutcome>,
    deadline: Instant,
    timeout: Duration,
) -> Result<Vec<u8>, ProcessError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(ReadOutcome::Bytes(bytes)) => Ok(bytes),
        Ok(ReadOutcome::TooLarge { limit_bytes }) => {
            Err(ProcessError::OutputTooLarge { limit_bytes })
        }
        Ok(ReadOutcome::Io(err)) => Err(ProcessError::Io(err)),
        Err(RecvTimeoutError::Timeout) => Err(ProcessError::TimedOut { timeout }),
        Err(RecvTimeoutError::Disconnected) => Err(ProcessError::Io(io::Error::new(
            ErrorKind::BrokenPipe,
            "subprocess output reader disconnected",
        ))),
    }
}

pub(super) fn duration_to_ms(timeout: Duration) -> u64 {
    u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
