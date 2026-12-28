use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{HerdrId, NonEmptyText, Timestamp};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationDimension {
    Ticket,
    PullRequest,
    Session,
    Checkout,
}

impl ObservationDimension {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ticket => "ticket",
            Self::PullRequest => "pull_request",
            Self::Session => "session",
            Self::Checkout => "checkout",
        }
    }
}

impl fmt::Display for ObservationDimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservationCoverage {
    Complete,
    Partial { scope: NonEmptyText },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum UnknownReason {
    SourceUnavailable { detail: NonEmptyText },
    PartialRead { scope: NonEmptyText },
    StaleBeyondBudget { observed_at: Timestamp },
    AgentStatusUnknown { terminal_id: HerdrId },
    Unobserved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Observation<T> {
    Fresh {
        value: T,
        observed_at: Timestamp,
    },
    Retained {
        value: T,
        observed_at: Timestamp,
        coverage: ObservationCoverage,
    },
    Unknown {
        reason: UnknownReason,
    },
}

impl<T> Observation<T> {
    #[must_use]
    pub const fn fresh(value: T, observed_at: Timestamp) -> Self {
        Self::Fresh { value, observed_at }
    }

    #[must_use]
    pub const fn retained(value: T, observed_at: Timestamp, coverage: ObservationCoverage) -> Self {
        Self::Retained {
            value,
            observed_at,
            coverage,
        }
    }

    #[must_use]
    pub const fn unknown(reason: UnknownReason) -> Self {
        Self::Unknown { reason }
    }

    #[must_use]
    pub const fn is_fresh(&self) -> bool {
        matches!(self, Self::Fresh { .. })
    }

    #[must_use]
    pub const fn is_retained(&self) -> bool {
        matches!(self, Self::Retained { .. })
    }

    #[must_use]
    pub const fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown { .. })
    }

    #[must_use]
    pub const fn has_complete_coverage(&self) -> bool {
        matches!(
            self,
            Self::Fresh { .. }
                | Self::Retained {
                    coverage: ObservationCoverage::Complete,
                    ..
                }
        )
    }

    #[must_use]
    pub const fn observed_at(&self) -> Option<&Timestamp> {
        match self {
            Self::Fresh { observed_at, .. } | Self::Retained { observed_at, .. } => {
                Some(observed_at)
            }
            Self::Unknown { .. } => None,
        }
    }

    #[must_use]
    pub const fn known_value(&self) -> Option<&T> {
        match self {
            Self::Fresh { value, .. } | Self::Retained { value, .. } => Some(value),
            Self::Unknown { .. } => None,
        }
    }

    #[must_use]
    pub const fn fresh_value(&self) -> Option<&T> {
        match self {
            Self::Fresh { value, .. } => Some(value),
            Self::Retained { .. } | Self::Unknown { .. } => None,
        }
    }

    #[must_use]
    pub const fn unknown_reason(&self) -> Option<&UnknownReason> {
        match self {
            Self::Unknown { reason } => Some(reason),
            Self::Fresh { .. } | Self::Retained { .. } => None,
        }
    }

    #[must_use]
    pub fn map<U>(self, transform: impl FnOnce(T) -> U) -> Observation<U> {
        match self {
            Self::Fresh { value, observed_at } => Observation::Fresh {
                value: transform(value),
                observed_at,
            },
            Self::Retained {
                value,
                observed_at,
                coverage,
            } => Observation::Retained {
                value: transform(value),
                observed_at,
                coverage,
            },
            Self::Unknown { reason } => Observation::Unknown { reason },
        }
    }
}
