use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_process::command::{
    CommandOptions, ProcessError, StreamPolicy, execute_command_raw,
};

use super::{WebhookError, WebhookSecret, WebhookUrl};

const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_TEMP_CONFIG_ATTEMPTS: usize = 64;
const TEMP_CONFIG_PREFIX: &str = ".agent-supervisor-webhook-cfg.";

static TEMP_CONFIG_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookRequest {
    pub url: WebhookUrl,
    pub secret: WebhookSecret,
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
    /// Delivers an authenticated webhook HTTP POST request and returns the observed HTTP status code.
    ///
    /// # Errors
    /// Returns [`WebhookError`] on transport, timeout, process, or HTTP framing failure.
    fn send(&self, request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError>;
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

    fn build_curl_command(&self, config_path: &Path, timeout_arg: &str) -> Command {
        // `-q` must be the first argument to disable ~/.curlrc overrides such as `--location`.
        let mut command = Command::new(&self.binary);
        command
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
                "--include",
                "--config",
            ])
            .arg(config_path)
            .args(["--data-binary", "@-"]);
        command
    }
}

impl WebhookTransport for CurlWebhookTransport {
    fn send(&self, request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        let config_file = TempConfigFile::create(request)?;
        let timeout_arg = ceiling_timeout_secs(self.timeout).to_string();
        let timeout_ms = u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX);

        let mut command = self.build_curl_command(config_file.path(), &timeout_arg);
        let options = CommandOptions::new(self.timeout)
            .with_stdout(StreamPolicy::Truncate {
                max_bytes: MAX_RESPONSE_BYTES,
            })
            .with_stderr(StreamPolicy::Truncate {
                max_bytes: MAX_STDERR_BYTES,
            });

        let output = execute_command_raw(&mut command, Some(&request.body), options).map_err(
            |err| match err {
                ProcessError::SpawnFailed(source) => WebhookError::SpawnFailed {
                    message: format!("failed to execute `{}`: {source}", self.binary.display()),
                },
                ProcessError::TimedOut { .. } => WebhookError::Timeout { timeout_ms },
                ProcessError::StdinWrite(source) => WebhookError::Io {
                    operation: "write webhook body to curl stdin",
                    source,
                },
                ProcessError::OutputTooLarge { limit_bytes } => WebhookError::Io {
                    operation: "read curl output",
                    source: io::Error::other(format!("output exceeded {limit_bytes} bytes")),
                },
                ProcessError::Io(source) => WebhookError::Io {
                    operation: "read curl output",
                    source,
                },
            },
        )?;

        let stderr = request
            .secret
            .redact_text(&String::from_utf8_lossy(&output.stderr));

        if output.exit_code != Some(0) {
            if output.exit_code == Some(28) {
                return Err(WebhookError::Timeout { timeout_ms });
            }
            return Err(WebhookError::Transport {
                exit_code: output.exit_code,
                detail: stderr,
            });
        }

        let stdout_text = String::from_utf8_lossy(&output.stdout);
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

struct TempConfigFile {
    path: PathBuf,
}

impl TempConfigFile {
    fn create(request: &WebhookRequest) -> Result<Self, WebhookError> {
        let dir = env::temp_dir();
        let pid = std::process::id();
        let secret = String::from_utf8_lossy(request.secret.as_bytes())
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let content = format!(
            "url = \"{}\"\nheader = \"Authorization: Bearer {secret}\"\n",
            request.url.as_str()
        );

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
