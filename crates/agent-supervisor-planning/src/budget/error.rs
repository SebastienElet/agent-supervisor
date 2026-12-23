use std::{error::Error, fmt};

use agent_supervisor_domain::{Timestamp, ValidationError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetError {
    InvalidConfig {
        reason: &'static str,
    },
    ClockRegression {
        previous: Timestamp,
        current: Timestamp,
    },
    Validation(ValidationError),
}

impl fmt::Display for BudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid budget configuration: {reason}"),
            Self::ClockRegression { previous, current } => write!(
                f,
                "budget timestamp `{current}` precedes historical wake-up `{previous}`"
            ),
            Self::Validation(err) => write!(f, "budget timestamp validation failed: {err}"),
        }
    }
}

impl Error for BudgetError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Validation(err) => Some(err),
            Self::InvalidConfig { .. } | Self::ClockRegression { .. } => None,
        }
    }
}
