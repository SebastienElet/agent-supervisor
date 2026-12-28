use std::{error::Error, fmt, io};

use super::machine::RunMode;

#[derive(Debug)]
pub enum StoreError {
    MissingHomeDirectory,
    Io {
        operation: &'static str,
        path: String,
        source: io::Error,
    },
    InvalidJson {
        path: String,
        source: serde_json::Error,
    },
    Sqlite {
        operation: &'static str,
        path: String,
        message: String,
    },
    Migration {
        operation: &'static str,
        path: String,
        reason: String,
    },
    ModeMismatch {
        expected: RunMode,
        found: RunMode,
    },
    UnsupportedSchemaVersion {
        found: u32,
        expected: u32,
    },
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },
    InvalidCombination {
        reason: &'static str,
    },
    InvalidTransition {
        from: &'static str,
        to: &'static str,
    },
    ClaimNumberNotIncreasing {
        previous: u64,
        attempted: u64,
    },
    DuplicateDecision {
        id: String,
    },
    DecisionNotFound {
        id: String,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHomeDirectory => {
                f.write_str("cannot resolve default state directory: HOME is missing or invalid")
            }
            Self::Io {
                operation,
                path,
                source,
            } => write!(f, "failed to {operation} `{path}`: {source}"),
            Self::InvalidJson { path, source } => {
                write!(f, "invalid state JSON in `{path}`: {source}")
            }
            Self::Sqlite {
                operation,
                path,
                message,
            } => write!(f, "SQLite failed to {operation} `{path}`: {message}"),
            Self::Migration {
                operation,
                path,
                reason,
            } => write!(
                f,
                "state migration failed to {operation} `{path}`: {reason}"
            ),
            Self::ModeMismatch { expected, found } => write!(
                f,
                "state mode mismatch: store expects `{expected}`, found `{found}`"
            ),
            Self::UnsupportedSchemaVersion { found, expected } => write!(
                f,
                "unsupported store schema_version {found}: expected {expected}"
            ),
            Self::InvalidField { field, reason } => {
                write!(f, "invalid store field `{field}`: {reason}")
            }
            Self::InvalidCombination { reason } => {
                write!(f, "invalid store state combination: {reason}")
            }
            Self::InvalidTransition { from, to } => {
                write!(f, "invalid decision transition from `{from}` to `{to}`")
            }
            Self::ClaimNumberNotIncreasing {
                previous,
                attempted,
            } => write!(
                f,
                "claim number {attempted} must be strictly greater than previous {previous}"
            ),
            Self::DuplicateDecision { id } => write!(f, "duplicate decision id `{id}`"),
            Self::DecisionNotFound { id } => write!(f, "active decision `{id}` not found"),
        }
    }
}

impl Error for StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidJson { source, .. } => Some(source),
            Self::MissingHomeDirectory
            | Self::Sqlite { .. }
            | Self::Migration { .. }
            | Self::ModeMismatch { .. }
            | Self::UnsupportedSchemaVersion { .. }
            | Self::InvalidField { .. }
            | Self::InvalidCombination { .. }
            | Self::InvalidTransition { .. }
            | Self::ClaimNumberNotIncreasing { .. }
            | Self::DuplicateDecision { .. }
            | Self::DecisionNotFound { .. } => None,
        }
    }
}
