use std::{error::Error, fmt, io, path::PathBuf, str::Utf8Error, time::Duration};

use agent_supervisor_domain::{HerdrId, ValidationError};

#[derive(Debug)]
pub enum HerdrError {
    EmptySnapshot,
    OutputTooLarge {
        limit: usize,
    },
    InvalidUtf8(Utf8Error),
    InvalidJson(serde_json::Error),
    ApiError {
        code: String,
        message: String,
    },
    UnexpectedResponseType {
        found: String,
    },
    InvalidSnapshot {
        reason: String,
    },
    Validation(ValidationError),
    InvalidConfig {
        field: &'static str,
        reason: &'static str,
    },
    SpawnFailed {
        program: PathBuf,
        source: io::Error,
    },
    CommandFailed {
        status_code: Option<i32>,
        stderr: String,
    },
    TimedOut {
        timeout: Duration,
    },
    GitCommandTimedOut {
        workspace_id: Option<HerdrId>,
        command: &'static str,
        timeout: Duration,
    },
    GitDeadlineExceeded {
        workspace_id: Option<HerdrId>,
        deadline: Duration,
    },
    GitCommandFailed {
        workspace_id: Option<HerdrId>,
        command: &'static str,
        status_code: Option<i32>,
        stderr: String,
    },
    Io(io::Error),
}

impl fmt::Display for HerdrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySnapshot => f.write_str("herdr snapshot output is empty"),
            Self::OutputTooLarge { limit } => {
                write!(f, "herdr snapshot output exceeds {limit} bytes")
            }
            Self::InvalidUtf8(err) => write!(f, "herdr snapshot is not valid UTF-8: {err}"),
            Self::InvalidJson(err) => write!(f, "herdr snapshot is not valid JSON: {err}"),
            Self::ApiError { code, message } => {
                write!(f, "herdr API returned error `{code}`: {message}")
            }
            Self::UnexpectedResponseType { found } => {
                write!(
                    f,
                    "unexpected herdr response type `{found}`: expected `session_snapshot`"
                )
            }
            Self::InvalidSnapshot { reason } => write!(f, "invalid herdr snapshot: {reason}"),
            Self::Validation(err) => write!(f, "herdr snapshot validation failed: {err}"),
            Self::InvalidConfig { field, reason } => {
                write!(f, "invalid herdr reader configuration `{field}`: {reason}")
            }
            Self::SpawnFailed { program, source } => {
                write!(
                    f,
                    "failed to spawn herdr binary `{}`: {source}",
                    program.display()
                )
            }
            Self::CommandFailed {
                status_code,
                stderr,
            } => match status_code {
                Some(code) if stderr.is_empty() => {
                    write!(f, "herdr api snapshot failed with exit code {code}")
                }
                Some(code) => {
                    write!(
                        f,
                        "herdr api snapshot failed with exit code {code}: {stderr}"
                    )
                }
                None if stderr.is_empty() => f.write_str("herdr api snapshot terminated by signal"),
                None => write!(f, "herdr api snapshot terminated by signal: {stderr}"),
            },
            Self::TimedOut { timeout } => {
                write!(f, "herdr api snapshot timed out after {timeout:?}")
            }
            Self::GitCommandTimedOut {
                workspace_id,
                command,
                timeout,
            } => match workspace_id {
                Some(id) => write!(
                    f,
                    "herdr workspace `{id}` git command `{command}` timed out after {timeout:?}"
                ),
                None => write!(
                    f,
                    "herdr workspace git command `{command}` timed out after {timeout:?}"
                ),
            },
            Self::GitDeadlineExceeded {
                workspace_id,
                deadline,
            } => match workspace_id {
                Some(id) => write!(
                    f,
                    "herdr workspace `{id}` git metadata read exceeded overall deadline of {deadline:?}"
                ),
                None => write!(
                    f,
                    "herdr workspace git metadata read exceeded overall deadline of {deadline:?}"
                ),
            },
            Self::GitCommandFailed {
                workspace_id,
                command,
                status_code,
                stderr,
            } => format_git_command_failed(f, workspace_id.as_ref(), command, *status_code, stderr),
            Self::Io(err) => write!(f, "I/O error while reading herdr snapshot: {err}"),
        }
    }
}

impl Error for HerdrError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidUtf8(err) => Some(err),
            Self::InvalidJson(err) => Some(err),
            Self::Validation(err) => Some(err),
            Self::SpawnFailed { source, .. } | Self::Io(source) => Some(source),
            Self::EmptySnapshot
            | Self::OutputTooLarge { .. }
            | Self::ApiError { .. }
            | Self::UnexpectedResponseType { .. }
            | Self::InvalidSnapshot { .. }
            | Self::InvalidConfig { .. }
            | Self::CommandFailed { .. }
            | Self::TimedOut { .. }
            | Self::GitCommandTimedOut { .. }
            | Self::GitDeadlineExceeded { .. }
            | Self::GitCommandFailed { .. } => None,
        }
    }
}

fn format_git_command_failed(
    f: &mut fmt::Formatter<'_>,
    workspace_id: Option<&HerdrId>,
    command: &str,
    status_code: Option<i32>,
    stderr: &str,
) -> fmt::Result {
    match workspace_id {
        Some(id) => write!(f, "herdr workspace `{id}` git command `{command}` "),
        None => write!(f, "herdr workspace git command `{command}` "),
    }?;
    match status_code {
        Some(code) if stderr.is_empty() => write!(f, "failed with exit code {code}"),
        Some(code) => write!(f, "failed with exit code {code}: {stderr}"),
        None if stderr.is_empty() => f.write_str("terminated by signal"),
        None => write!(f, "terminated by signal: {stderr}"),
    }
}

impl From<ValidationError> for HerdrError {
    fn from(value: ValidationError) -> Self {
        Self::Validation(value)
    }
}
