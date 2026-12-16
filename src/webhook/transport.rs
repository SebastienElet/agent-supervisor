use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use crate::state::Timestamp;

use super::{
    HEADER_DELIVERY_ID, HEADER_SIGNATURE, HEADER_TIMESTAMP, WebhookError, WebhookUrl,
    config::sanitize_diagnostic,
};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const READ_CHUNK_BYTES: usize = 4 * 1024;
const MAX_TEMP_CONFIG_ATTEMPTS: usize = 64;
const TEMP_CONFIG_PREFIX: &str = ".agent-supervisor-webhook-cfg.";

static TEMP_CONFIG_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedWebhookRequest {
    pub url: WebhookUrl,
    pub delivery_id: String,
    pub timestamp: Timestamp,
    pub signature: String,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebhookHttpResponse {
    pub status_code: u16,
}

impl WebhookHttpResponse {
    #[must_use]
    pub const fn is_accepted(self) -> bool {
        self.status_code >= 200 && self.status_code < 300
    }
}

pub trait WebhookTransport {
    /// Delivers a signed webhook HTTP POST request and returns the observed HTTP status code.
    ///
    /// # Errors
    /// Returns [`WebhookError`] on transport, timeout, process, or HTTP framing failure.
    fn send(&self, request: &SignedWebhookRequest) -> Result<WebhookHttpResponse, WebhookError>;
}

#[derive(Debug, Clone)]
pub struct CurlWebhookTransport {
    binary: PathBuf,
    timeout: Duration,
}

impl CurlWebhookTransport {
    /// Creates a `curl`-backed webhook HTTP transport with an explicit timeout.
    ///
    /// # Errors
    /// Returns [`WebhookError::InvalidConfig`] if `timeout` is zero.
    pub fn new(timeout: Duration) -> Result<Self, WebhookError> {
        Self::with_binary("curl", timeout)
    }

    /// Creates a `curl`-backed webhook HTTP transport using a custom executable path.
    ///
    /// # Errors
    /// Returns [`WebhookError::InvalidConfig`] if `timeout` is zero.
    pub fn with_binary(
        binary: impl Into<PathBuf>,
        timeout: Duration,
    ) -> Result<Self, WebhookError> {
        if timeout.is_zero() {
            return Err(WebhookError::InvalidConfig {
                field: "timeout",
                reason: "webhook timeout must be > 0",
            });
        }
        Ok(Self {
            binary: binary.into(),
            timeout,
        })
    }

    #[must_use]
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }
}

impl CurlWebhookTransport {
    fn spawn_curl(
        &self,
        request: &SignedWebhookRequest,
        config_path: &Path,
        timeout_arg: &str,
    ) -> Result<Child, WebhookError> {
        let timestamp_header = format!("{HEADER_TIMESTAMP}: {}", request.timestamp);
        let signature_header = format!("{HEADER_SIGNATURE}: {}", request.signature);
        let delivery_header = format!("{HEADER_DELIVERY_ID}: {}", request.delivery_id);

        // `-q` must be the first argument to disable ~/.curlrc overrides such as `--location`.
        Command::new(&self.binary)
            .arg("-q")
            .args([
                "--silent",
                "--show-error",
                "--request",
                "POST",
                "--max-redirs",
                "0",
                "--connect-timeout",
                timeout_arg,
                "--max-time",
                timeout_arg,
                "--header",
                "Expect:",
                "--header",
                "Content-Type: application/json",
                "--header",
                &timestamp_header,
                "--header",
                &signature_header,
                "--header",
                &delivery_header,
                "--include",
                "--config",
            ])
            .arg(config_path)
            .args(["--data-binary", "@-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| WebhookError::SpawnFailed {
                message: format!("failed to execute `{}`: {err}", self.binary.display()),
            })
    }
}

impl WebhookTransport for CurlWebhookTransport {
    fn send(&self, request: &SignedWebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        let config_file = TempConfigFile::create(&request.url)?;
        let timeout_arg = ceiling_timeout_secs(self.timeout).to_string();
        let timeout_ms = u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX);

        let mut child = self.spawn_curl(request, config_file.path(), &timeout_arg)?;

        let Some(stdout_pipe) = child.stdout.take() else {
            kill_and_reap(&mut child);
            return Err(WebhookError::Io {
                operation: "capture curl stdout",
                source: io::Error::other("missing piped stdout handle"),
            });
        };
        let Some(stderr_pipe) = child.stderr.take() else {
            kill_and_reap(&mut child);
            return Err(WebhookError::Io {
                operation: "capture curl stderr",
                source: io::Error::other("missing piped stderr handle"),
            });
        };

        let stdout_rx = spawn_draining_reader(stdout_pipe, MAX_RESPONSE_BYTES);
        let stderr_rx = spawn_draining_reader(stderr_pipe, MAX_STDERR_BYTES);

        if let Some(mut stdin) = child.stdin.take() {
            if let Err(err) = stdin.write_all(&request.body)
                && err.kind() != ErrorKind::BrokenPipe
            {
                kill_and_reap(&mut child);
                return Err(WebhookError::Io {
                    operation: "write webhook body to curl stdin",
                    source: err,
                });
            }
            drop(stdin);
        }

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        kill_and_reap(&mut child);
                        return Err(WebhookError::Timeout { timeout_ms });
                    }
                    thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
                }
                Err(err) => {
                    kill_and_reap(&mut child);
                    return Err(WebhookError::Io {
                        operation: "wait for curl",
                        source: err,
                    });
                }
            }
        };

        let stdout_bytes = recv_reader(&stdout_rx, deadline, timeout_ms)?;
        let stderr_bytes = recv_reader(&stderr_rx, deadline, timeout_ms)?;
        let stderr = sanitize_diagnostic(&String::from_utf8_lossy(&stderr_bytes));

        if !status.success() {
            if status.code() == Some(28) {
                return Err(WebhookError::Timeout { timeout_ms });
            }
            return Err(WebhookError::Transport {
                exit_code: status.code(),
                detail: stderr,
            });
        }

        let stdout_text = String::from_utf8_lossy(&stdout_bytes);
        let status_code = parse_http_status_code(&stdout_text)?;
        Ok(WebhookHttpResponse { status_code })
    }
}

/// Parses the final HTTP status code from a `curl --include` response header stream.
///
/// Skips `1xx` interim responses (such as `100 Continue`) and rejects missing or malformed status
/// lines.
///
/// # Errors
/// Returns [`WebhookError::MalformedHttpResponse`] if no valid final HTTP status line exists.
pub fn parse_http_status_code(raw: &str) -> Result<u16, WebhookError> {
    let mut remaining = raw;

    loop {
        let Some((status_line, after_status)) = split_line(remaining) else {
            return Err(WebhookError::MalformedHttpResponse {
                reason: "missing HTTP status line",
            });
        };
        let status_code = parse_status_line(status_line)?;

        let mut cursor = after_status;
        let body = loop {
            let Some((line, next)) = split_line(cursor) else {
                return Err(WebhookError::MalformedHttpResponse {
                    reason: "missing blank line terminating HTTP headers",
                });
            };
            if line.is_empty() {
                break next;
            }
            cursor = next;
        };

        if (100..200).contains(&status_code) && body.starts_with("HTTP/") {
            remaining = body;
            continue;
        }

        return Ok(status_code);
    }
}

fn split_line(input: &str) -> Option<(&str, &str)> {
    let (line, rest) = input.split_once('\n')?;
    Some((line.strip_suffix('\r').unwrap_or(line), rest))
}

fn parse_status_line(status_line: &str) -> Result<u16, WebhookError> {
    let mut parts = status_line.split_whitespace();
    let version = parts.next().ok_or(WebhookError::MalformedHttpResponse {
        reason: "empty HTTP status line",
    })?;
    if !version.starts_with("HTTP/") {
        return Err(WebhookError::MalformedHttpResponse {
            reason: "status line does not start with `HTTP/`",
        });
    }
    let code_str = parts.next().ok_or(WebhookError::MalformedHttpResponse {
        reason: "missing HTTP status code",
    })?;
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WebhookError::MalformedHttpResponse {
            reason: "HTTP status code must be three ASCII digits",
        });
    }
    code_str
        .parse::<u16>()
        .map_err(|_| WebhookError::MalformedHttpResponse {
            reason: "invalid HTTP status code",
        })
}

const fn ceiling_timeout_secs(timeout: Duration) -> u64 {
    let whole = timeout.as_secs();
    if timeout.subsec_nanos() > 0 {
        whole.saturating_add(1)
    } else if whole == 0 {
        1
    } else {
        whole
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_draining_reader<R: Read + Send + 'static>(
    mut reader: R,
    max_retained: usize,
) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut retained = Vec::new();
        let mut chunk = [0_u8; READ_CHUNK_BYTES];
        let result = loop {
            match reader.read(&mut chunk) {
                Ok(0) => break Ok(retained),
                Ok(count) => {
                    if let Some(slice) = chunk.get(..count) {
                        let remaining = max_retained.saturating_sub(retained.len());
                        if remaining > 0 {
                            let take = remaining.min(slice.len());
                            if let Some(prefix) = slice.get(..take) {
                                retained.extend_from_slice(prefix);
                            }
                        }
                    }
                }
                Err(err) => break Err(err),
            }
        };
        let _ = tx.send(result);
    });
    rx
}

fn recv_reader(
    rx: &mpsc::Receiver<io::Result<Vec<u8>>>,
    deadline: Instant,
    timeout_ms: u64,
) -> Result<Vec<u8>, WebhookError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(source)) => Err(WebhookError::Io {
            operation: "read curl output",
            source,
        }),
        Err(RecvTimeoutError::Timeout) => Err(WebhookError::Timeout { timeout_ms }),
        Err(RecvTimeoutError::Disconnected) => Err(WebhookError::Io {
            operation: "read curl output",
            source: io::Error::new(ErrorKind::BrokenPipe, "curl output reader disconnected"),
        }),
    }
}

struct TempConfigFile {
    path: PathBuf,
}

impl TempConfigFile {
    fn create(url: &WebhookUrl) -> Result<Self, WebhookError> {
        let dir = env::temp_dir();
        let pid = std::process::id();
        let content = format!("url = \"{}\"\n", url.as_str());

        for _ in 0..MAX_TEMP_CONFIG_ATTEMPTS {
            let seq = TEMP_CONFIG_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!("{TEMP_CONFIG_PREFIX}{pid}.{seq}"));
            match create_private_file(&candidate) {
                Ok(mut file) => {
                    if let Err(source) = file.write_all(content.as_bytes()) {
                        drop(file);
                        let _ = fs::remove_file(&candidate);
                        return Err(WebhookError::Io {
                            operation: "write curl config",
                            source,
                        });
                    }
                    drop(file);
                    return Ok(Self { path: candidate });
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(source) => {
                    return Err(WebhookError::Io {
                        operation: "create curl config",
                        source,
                    });
                }
            }
        }

        Err(WebhookError::Io {
            operation: "allocate unique curl config",
            source: io::Error::new(
                ErrorKind::AlreadyExists,
                "exhausted unique temporary config attempts",
            ),
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempConfigFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}
