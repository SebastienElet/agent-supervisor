use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use super::{
    ActiveWorktree, HerdrError, HerdrSnapshot, MAX_SNAPSHOT_BYTES,
    parse::{parse_snapshot_with_limit, try_parse_api_error},
};

pub const READ_ONLY_ARGS: [&str; 2] = ["api", "snapshot"];
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_STDERR_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 8 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);

struct BoundedRead {
    bytes: Vec<u8>,
    exceeded: bool,
}

fn read_bounded<R: Read>(
    mut reader: R,
    limit: usize,
    stop_on_overflow: bool,
    overflow_flag: Option<&AtomicBool>,
) -> io::Result<BoundedRead> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; READ_CHUNK_BYTES];
    let mut exceeded = false;

    loop {
        let count = reader.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        let Some(slice) = chunk.get(..count) else {
            break;
        };
        let remaining = limit.saturating_sub(bytes.len());
        if slice.len() > remaining {
            exceeded = true;
            if let Some(prefix) = slice.get(..remaining) {
                bytes.extend_from_slice(prefix);
            }
            if let Some(flag) = overflow_flag {
                flag.store(true, Ordering::Release);
            }
            if stop_on_overflow {
                break;
            }
        } else {
            bytes.extend_from_slice(slice);
        }
    }

    Ok(BoundedRead { bytes, exceeded })
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Debug, Clone)]
pub struct HerdrSnapshotReader {
    program: PathBuf,
    timeout: Duration,
    max_output_bytes: usize,
}

impl HerdrSnapshotReader {
    #[must_use]
    pub fn new() -> Self {
        Self::with_program("herdr")
    }

    #[must_use]
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: MAX_SNAPSHOT_BYTES,
        }
    }

    /// Overrides the subprocess timeout.
    ///
    /// # Errors
    /// Returns [`HerdrError::InvalidConfig`] if `timeout` is zero.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, HerdrError> {
        if timeout.is_zero() {
            return Err(HerdrError::InvalidConfig {
                field: "timeout",
                reason: "must be > 0",
            });
        }
        self.timeout = timeout;
        Ok(self)
    }

    /// Overrides the maximum accepted stdout size in bytes.
    ///
    /// # Errors
    /// Returns [`HerdrError::InvalidConfig`] if `max_output_bytes` is zero.
    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Result<Self, HerdrError> {
        if max_output_bytes == 0 {
            return Err(HerdrError::InvalidConfig {
                field: "max_output_bytes",
                reason: "must be >= 1",
            });
        }
        self.max_output_bytes = max_output_bytes;
        Ok(self)
    }

    #[must_use]
    pub fn program(&self) -> &Path {
        &self.program
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    #[must_use]
    pub const fn max_output_bytes(&self) -> usize {
        self.max_output_bytes
    }

    /// Runs `<program> api snapshot` in read-only mode and returns the validated snapshot.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if execution, timeout/size limits, or snapshot validation fails.
    pub fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.read_snapshot_with_worktrees()
            .map(|(snapshot, _)| snapshot)
    }

    /// Runs `<program> api snapshot` in read-only mode and returns both the validated normalized
    /// snapshot and active workspace checkout descriptors kept out of serialized snapshots.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if execution, timeout/size limits, or snapshot validation fails.
    pub fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        let mut child = Command::new(&self.program)
            .args(READ_ONLY_ARGS)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| HerdrError::SpawnFailed {
                program: self.program.clone(),
                source,
            })?;

        let Some(stdout) = child.stdout.take() else {
            kill_and_reap(&mut child);
            return Err(HerdrError::Io(io::Error::other(
                "missing piped stdout handle",
            )));
        };
        let Some(stderr) = child.stderr.take() else {
            kill_and_reap(&mut child);
            return Err(HerdrError::Io(io::Error::other(
                "missing piped stderr handle",
            )));
        };

        let stdout_limit = self.max_output_bytes;
        let stdout_overflowed = Arc::new(AtomicBool::new(false));
        let stdout_overflow_writer = Arc::clone(&stdout_overflowed);
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let (stderr_tx, stderr_rx) = mpsc::channel();

        thread::spawn(move || {
            let result = read_bounded(
                stdout,
                stdout_limit,
                true,
                Some(stdout_overflow_writer.as_ref()),
            );
            let _ = stdout_tx.send(result);
        });
        thread::spawn(move || {
            let result = read_bounded(stderr, MAX_STDERR_BYTES, false, None);
            let _ = stderr_tx.send(result);
        });

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            if stdout_overflowed.load(Ordering::Acquire) {
                kill_and_reap(&mut child);
                return Err(HerdrError::OutputTooLarge {
                    limit: self.max_output_bytes,
                });
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        kill_and_reap(&mut child);
                        return Err(HerdrError::TimedOut {
                            timeout: self.timeout,
                        });
                    }
                    thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
                }
                Err(err) => {
                    kill_and_reap(&mut child);
                    return Err(HerdrError::Io(err));
                }
            }
        };

        let stdout_read = recv_bounded(&stdout_rx, deadline, self.timeout)?;
        if stdout_read.exceeded {
            return Err(HerdrError::OutputTooLarge {
                limit: self.max_output_bytes,
            });
        }
        let stderr_read = recv_bounded(&stderr_rx, deadline, self.timeout)?;

        if !status.success() {
            if let Some(api_err) = try_parse_api_error(&stdout_read.bytes) {
                return Err(api_err);
            }
            let stderr_text = String::from_utf8_lossy(&stderr_read.bytes)
                .trim()
                .to_owned();
            return Err(HerdrError::CommandFailed {
                status_code: status.code(),
                stderr: stderr_text,
            });
        }

        let mut snapshot = parse_snapshot_with_limit(&stdout_read.bytes, self.max_output_bytes)?;
        let (identities, active_worktrees) = super::sessions::read(&stdout_read.bytes)?;
        snapshot.set_active_issue_sessions(identities);
        Ok((snapshot, active_worktrees))
    }
}

fn recv_bounded(
    rx: &mpsc::Receiver<io::Result<BoundedRead>>,
    deadline: Instant,
    timeout: Duration,
) -> Result<BoundedRead, HerdrError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(Ok(read)) => Ok(read),
        Ok(Err(err)) => Err(HerdrError::Io(err)),
        Err(RecvTimeoutError::Timeout) => Err(HerdrError::TimedOut { timeout }),
        Err(RecvTimeoutError::Disconnected) => Err(HerdrError::Io(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "subprocess output reader disconnected",
        ))),
    }
}

impl Default for HerdrSnapshotReader {
    fn default() -> Self {
        Self::new()
    }
}
