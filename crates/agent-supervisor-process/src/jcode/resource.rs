use std::{
    ffi::OsStr,
    io::{self, ErrorKind, Read},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use crate::command::{DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_POLL_INTERVAL, ProcessError};

use super::ResourceUsage;

const READ_CHUNK_BYTES: usize = 8 * 1024;

const FORBIDDEN_SECRET_EXACT: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "BKT_TOKEN",
    "BITBUCKET_TOKEN",
    "LINEAR_API_KEY",
    "AGENT_SUPERVISOR_WEBHOOK_URL",
    "AGENT_SUPERVISOR_WEBHOOK_SECRET",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasuredCommandOutput {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub resource_usage: ResourceUsage,
}

#[must_use]
pub fn is_forbidden_env_var(name: &str) -> bool {
    FORBIDDEN_SECRET_EXACT
        .iter()
        .any(|blocked| blocked.eq_ignore_ascii_case(name))
        || name
            .to_ascii_uppercase()
            .starts_with("AGENT_SUPERVISOR_WEBHOOK_")
}

#[must_use]
pub fn build_isolated_command(
    program: &OsStr,
    worktree: &Path,
    isolated_home: &Path,
    allowed_env_vars: &[String],
) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .current_dir(worktree)
        .env("HOME", isolated_home)
        .env("TMPDIR", isolated_home)
        .env("XDG_CONFIG_HOME", isolated_home.join(".config"))
        .env("XDG_CACHE_HOME", isolated_home.join(".cache"))
        .env("XDG_STATE_HOME", isolated_home.join(".state"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("DO_NOT_TRACK", "1");

    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }

    for var in allowed_env_vars {
        if var.is_empty() || is_forbidden_env_var(var) {
            continue;
        }
        if let Some(value) = std::env::var_os(var) {
            command.env(var, value);
        }
    }

    command
}

/// Executes `command` with bounded output streams, hard timeout, wall-clock duration, and
/// best-effort peak RSS sampling.
///
/// # Errors
/// Returns [`ProcessError`] if spawning fails, the timeout elapses, output exceeds the bound,
/// or reading child streams fails.
pub fn run_measured_command(
    command: &mut Command,
    timeout: Duration,
) -> Result<MeasuredCommandOutput, ProcessError> {
    let start = Instant::now();
    let deadline = start.checked_add(timeout).ok_or_else(|| {
        ProcessError::Io(io::Error::new(
            ErrorKind::InvalidInput,
            "timeout exceeds clock range",
        ))
    })?;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn().map_err(ProcessError::SpawnFailed)?;
    let child_pid = child.id();

    let stdout_overflowed = Arc::new(AtomicBool::new(false));
    let stderr_overflowed = Arc::new(AtomicBool::new(false));

    let stdout_pipe = child.stdout.take();
    let stdout_rx = attach_reader(
        &mut child,
        stdout_pipe,
        Arc::clone(&stdout_overflowed),
        "child stdout pipe unavailable",
    )?;
    let stderr_pipe = child.stderr.take();
    let stderr_rx = attach_reader(
        &mut child,
        stderr_pipe,
        Arc::clone(&stderr_overflowed),
        "child stderr pipe unavailable",
    )?;

    let mut peak_rss_kib: Option<u64> = sample_peak_rss_kib(child_pid);

    let status = loop {
        if stdout_overflowed.load(Ordering::Acquire) || stderr_overflowed.load(Ordering::Acquire) {
            kill_and_reap(&mut child);
            return Err(ProcessError::OutputTooLarge {
                limit_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            });
        }
        if let Some(sample) = sample_peak_rss_kib(child_pid) {
            peak_rss_kib = Some(peak_rss_kib.map_or(sample, |prev| prev.max(sample)));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_and_reap(&mut child);
                    return Err(ProcessError::TimedOut { timeout });
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(remaining.min(DEFAULT_POLL_INTERVAL));
            }
            Err(err) => {
                kill_and_reap(&mut child);
                return Err(ProcessError::Io(err));
            }
        }
    };

    let stdout = receive_stream(&stdout_rx, deadline, timeout)?;
    let stderr = receive_stream(&stderr_rx, deadline, timeout)?;
    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let resource_usage = ResourceUsage {
        elapsed_ms,
        stdout_bytes: stdout.len(),
        stderr_bytes: stderr.len(),
        peak_rss_kib,
    };

    Ok(MeasuredCommandOutput {
        exit_code: status.code(),
        stdout,
        stderr,
        resource_usage,
    })
}

enum ReadOutcome {
    Bytes(Vec<u8>),
    TooLarge { limit_bytes: usize },
    Io(io::Error),
}

fn attach_reader<R: Read + Send + 'static>(
    child: &mut Child,
    pipe: Option<R>,
    overflowed: Arc<AtomicBool>,
    missing_message: &'static str,
) -> Result<mpsc::Receiver<ReadOutcome>, ProcessError> {
    let Some(mut reader) = pipe else {
        kill_and_reap(child);
        return Err(ProcessError::Io(io::Error::other(missing_message)));
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; READ_CHUNK_BYTES];
        let outcome = loop {
            match reader.read(&mut chunk) {
                Ok(0) => break ReadOutcome::Bytes(bytes),
                Ok(count) => {
                    let Some(slice) = chunk.get(..count) else {
                        break ReadOutcome::Bytes(bytes);
                    };
                    let remaining = DEFAULT_MAX_OUTPUT_BYTES.saturating_sub(bytes.len());
                    if slice.len() > remaining {
                        overflowed.store(true, Ordering::Release);
                        break ReadOutcome::TooLarge {
                            limit_bytes: DEFAULT_MAX_OUTPUT_BYTES,
                        };
                    }
                    bytes.extend_from_slice(slice);
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => break ReadOutcome::Io(err),
            }
        };
        let _ = tx.send(outcome);
    });
    Ok(rx)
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

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(target_os = "linux")]
fn sample_peak_rss_kib(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut vm_hwm = None;
    let mut vm_rss = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            vm_hwm = parse_kib_field(rest);
        } else if let Some(rest) = line.strip_prefix("VmRSS:") {
            vm_rss = parse_kib_field(rest);
        }
    }
    vm_hwm.or(vm_rss)
}

#[cfg(target_os = "linux")]
fn parse_kib_field(raw: &str) -> Option<u64> {
    raw.split_whitespace().next()?.parse::<u64>().ok()
}

#[cfg(not(target_os = "linux"))]
const fn sample_peak_rss_kib(_pid: u32) -> Option<u64> {
    None
}
