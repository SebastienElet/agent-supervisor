use agent_supervisor_domain::{Timestamp, ValidationError};
use std::{error::Error, fmt};

#[derive(Debug)]
pub enum PlanningError {
    InvalidConfig {
        reason: &'static str,
    },
    ClockRegression {
        previous: Timestamp,
        current: Timestamp,
    },
    Validation(ValidationError),
}

impl fmt::Display for PlanningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid run configuration: {reason}"),
            Self::ClockRegression { previous, current } => write!(
                f,
                "run timestamp `{current}` precedes previous state timestamp `{previous}`"
            ),
            Self::Validation(err) => write!(f, "state validation failed: {err}"),
        }
    }
}

impl Error for PlanningError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Validation(err) => Some(err),
            Self::InvalidConfig { .. } | Self::ClockRegression { .. } => None,
        }
    }
}
