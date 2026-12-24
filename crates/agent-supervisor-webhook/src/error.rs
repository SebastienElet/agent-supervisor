use std::{error::Error, fmt, io};

#[derive(Debug)]
pub enum WebhookError {
    MissingUrl,
    MissingSecret,
    MissingDestinationEnv {
        destination: String,
        field: &'static str,
        env_var: String,
    },
    InvalidConfig {
        field: &'static str,
        reason: &'static str,
    },
    InvalidUrl {
        reason: &'static str,
    },
    SecretFile {
        message: String,
    },
    Serialization {
        message: String,
    },
    Io {
        operation: &'static str,
        source: io::Error,
    },
    SpawnFailed {
        message: String,
    },
    Timeout {
        timeout_ms: u64,
    },
    Transport {
        exit_code: Option<i32>,
        detail: String,
    },
    MalformedHttpResponse {
        reason: &'static str,
    },
    HttpStatus {
        status_code: u16,
    },
}

impl fmt::Display for WebhookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingUrl => {
                f.write_str("webhook URL is not set (AGENT_SUPERVISOR_WEBHOOK_URL)")
            }
            Self::MissingSecret => {
                f.write_str("webhook secret is not set (AGENT_SUPERVISOR_WEBHOOK_SECRET)")
            }
            Self::MissingDestinationEnv {
                destination,
                field,
                env_var,
            } => write!(
                f,
                "webhook {field} for destination `{destination}` is not set ({env_var})"
            ),
            Self::InvalidConfig { field, reason } => {
                write!(f, "invalid webhook configuration for `{field}`: {reason}")
            }
            Self::InvalidUrl { reason } => write!(f, "invalid webhook URL: {reason}"),
            Self::SecretFile { message } => f.write_str(message),
            Self::Serialization { message } => {
                write!(f, "failed to serialize webhook payload: {message}")
            }
            Self::Io { operation, source } => {
                write!(f, "webhook I/O error during {operation}: {source}")
            }
            Self::SpawnFailed { message } => {
                write!(f, "failed to spawn webhook HTTP client: {message}")
            }
            Self::Timeout { timeout_ms } => {
                write!(f, "webhook delivery timed out after {timeout_ms} ms")
            }
            Self::Transport { exit_code, detail } => match (exit_code, detail.is_empty()) {
                (Some(code), false) => {
                    write!(f, "webhook transport failed (exit {code}): {detail}")
                }
                (Some(code), true) => write!(f, "webhook transport failed (exit {code})"),
                (None, false) => write!(f, "webhook transport failed: {detail}"),
                (None, true) => f.write_str("webhook transport failed"),
            },
            Self::MalformedHttpResponse { reason } => {
                write!(f, "malformed webhook HTTP response: {reason}")
            }
            Self::HttpStatus { status_code } => {
                write!(f, "webhook rejected request with HTTP {status_code}")
            }
        }
    }
}

impl Error for WebhookError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::MissingUrl
            | Self::MissingSecret
            | Self::MissingDestinationEnv { .. }
            | Self::InvalidConfig { .. }
            | Self::InvalidUrl { .. }
            | Self::SecretFile { .. }
            | Self::Serialization { .. }
            | Self::SpawnFailed { .. }
            | Self::Timeout { .. }
            | Self::Transport { .. }
            | Self::MalformedHttpResponse { .. }
            | Self::HttpStatus { .. } => None,
        }
    }
}
