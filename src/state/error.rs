use std::{error::Error, fmt};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },
    InvalidEventId {
        reason: &'static str,
    },
    InvalidCombination {
        reason: &'static str,
    },
    DuplicateIdentifier {
        kind: &'static str,
        id: String,
    },
    UnsupportedSchemaVersion {
        found: u32,
        expected: u32,
    },
    AdapterSourceMismatch {
        adapter: &'static str,
        found: &'static str,
    },
    ConflictingPartialError {
        scope: String,
    },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidField { field, reason } => {
                write!(f, "invalid field `{field}`: {reason}")
            }
            Self::InvalidEventId { reason } => write!(f, "invalid event id: {reason}"),
            Self::InvalidCombination { reason } => write!(f, "invalid state combination: {reason}"),
            Self::DuplicateIdentifier { kind, id } => {
                write!(f, "duplicate {kind} identifier `{id}`")
            }
            Self::UnsupportedSchemaVersion { found, expected } => {
                write!(f, "unsupported schema_version {found}: expected {expected}")
            }
            Self::AdapterSourceMismatch { adapter, found } => {
                write!(
                    f,
                    "adapter `{adapter}` cannot emit items or errors for `{found}`"
                )
            }
            Self::ConflictingPartialError { scope } => {
                write!(
                    f,
                    "item `{scope}` cannot be present while also listed in partial_errors"
                )
            }
        }
    }
}

impl Error for ValidationError {}
