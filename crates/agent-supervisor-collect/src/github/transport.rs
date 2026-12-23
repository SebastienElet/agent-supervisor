use std::{path::PathBuf, process::Command, time::Duration};

use agent_supervisor_process::command::{
    CommandOptions, ProcessError, StreamPolicy, execute_command_raw,
};

use super::{DigestError, GraphqlRequest};

const MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawGraphqlResponse {
    pub status_code: u16,
    pub body: String,
}

pub trait GraphqlTransport {
    /// Executes a single GraphQL request and returns the raw HTTP status and response body.
    ///
    /// # Errors
    /// Returns [`DigestError`] on transport, timeout, or HTTP framing failure.
    fn execute(&self, request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError>;
}

#[derive(Debug, Clone)]
pub struct GhCliTransport {
    binary: PathBuf,
    timeout: Duration,
}

impl GhCliTransport {
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self {
            binary: PathBuf::from("gh"),
            timeout,
        }
    }

    #[must_use]
    pub const fn with_binary(binary: PathBuf, timeout: Duration) -> Self {
        Self { binary, timeout }
    }
}

impl GraphqlTransport for GhCliTransport {
    fn execute(&self, request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
        let payload = serde_json::to_vec(request).map_err(|err| DigestError::InvalidJson {
            message: format!("failed to serialize GraphQL request: {err}"),
        })?;

        let mut command = Command::new(&self.binary);
        command.args(["api", "graphql", "--include", "--input", "-"]);
        let options = CommandOptions::new(self.timeout)
            .with_stdout(StreamPolicy::Reject {
                max_bytes: MAX_STDOUT_BYTES,
            })
            .with_stderr(StreamPolicy::Truncate {
                max_bytes: MAX_STDERR_BYTES,
            });

        let output =
            execute_command_raw(&mut command, Some(&payload), options).map_err(
                |err| match err {
                    ProcessError::SpawnFailed(source) => DigestError::SpawnFailed {
                        message: format!("failed to execute `{}`: {source}", self.binary.display()),
                    },
                    ProcessError::TimedOut { .. } => DigestError::Timeout {
                        timeout_secs: self.timeout.as_secs(),
                    },
                    ProcessError::OutputTooLarge { limit_bytes } => DigestError::CommandFailed {
                        exit_code: None,
                        stderr: format!("gh output exceeded {limit_bytes} bytes"),
                    },
                    ProcessError::StdinWrite(source) => DigestError::CommandFailed {
                        exit_code: None,
                        stderr: format!("failed to write request to gh stdin: {source}"),
                    },
                    ProcessError::Io(source) => DigestError::CommandFailed {
                        exit_code: None,
                        stderr: format!("failed while waiting for gh: {source}"),
                    },
                },
            )?;

        let stdout =
            String::from_utf8(output.stdout).map_err(|_| DigestError::MalformedHttpResponse {
                reason: "gh stdout was not valid UTF-8",
            })?;
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();

        // `gh api graphql` exits with code 1 on HTTP 200 responses that include a GraphQL `errors`
        // array, while still writing the full HTTP status, headers, and JSON body to stdout.
        if stdout.starts_with("HTTP/") {
            return parse_http_response(&stdout);
        }

        if output.exit_code != Some(0) {
            return Err(DigestError::CommandFailed {
                exit_code: output.exit_code,
                stderr,
            });
        }

        Err(DigestError::MalformedHttpResponse {
            reason: "gh succeeded without a valid HTTP status header",
        })
    }
}

/// Parses raw `gh api --include` HTTP status/header output into a status code and body.
///
/// # Errors
/// Returns [`DigestError::MalformedHttpResponse`] for invalid framing or retry delays.
/// A server retry delay returns [`DigestError::RateLimited`] with the original response.
pub fn parse_http_response(raw: &str) -> Result<RawGraphqlResponse, DigestError> {
    let mut remaining = raw;

    loop {
        let Some((status_line, after_status)) = split_line(remaining) else {
            return Err(DigestError::MalformedHttpResponse {
                reason: "missing HTTP status line",
            });
        };
        let status_code = parse_status_code(status_line)?;

        let mut retry_after = None;
        let mut cursor = after_status;
        let body = loop {
            let Some((line, next)) = split_line(cursor) else {
                return Err(DigestError::MalformedHttpResponse {
                    reason: "missing blank line separating HTTP headers and body",
                });
            };
            if line.is_empty() {
                break next;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("retry-after")
            {
                retry_after = Some(value.trim().parse::<u64>().map_err(|_| {
                    DigestError::MalformedHttpResponse {
                        reason: "invalid Retry-After header",
                    }
                })?);
            }
            cursor = next;
        };

        if (100..200).contains(&status_code) && body.starts_with("HTTP/") {
            remaining = body;
            continue;
        }

        let response = RawGraphqlResponse {
            status_code,
            body: body.to_owned(),
        };
        if let Some(retry_after_secs) = retry_after {
            return Err(DigestError::RateLimited {
                retry_after_secs,
                response,
            });
        }
        return Ok(response);
    }
}

fn split_line(input: &str) -> Option<(&str, &str)> {
    let (line, rest) = input.split_once('\n')?;
    Some((line.strip_suffix('\r').unwrap_or(line), rest))
}

fn parse_status_code(status_line: &str) -> Result<u16, DigestError> {
    let mut parts = status_line.split_whitespace();
    let version = parts.next().ok_or(DigestError::MalformedHttpResponse {
        reason: "empty HTTP status line",
    })?;
    if !version.starts_with("HTTP/") {
        return Err(DigestError::MalformedHttpResponse {
            reason: "status line does not start with `HTTP/`",
        });
    }
    let code_str = parts.next().ok_or(DigestError::MalformedHttpResponse {
        reason: "missing HTTP status code",
    })?;
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DigestError::MalformedHttpResponse {
            reason: "HTTP status code must be three ASCII digits",
        });
    }
    code_str
        .parse::<u16>()
        .map_err(|_| DigestError::MalformedHttpResponse {
            reason: "invalid HTTP status code",
        })
}
