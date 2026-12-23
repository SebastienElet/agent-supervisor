use std::{sync::Mutex, time::Duration};

use agent_supervisor_domain::{Timestamp, ValidationError};

use super::ClaimError;

pub const DEFAULT_LEASE_DURATION_SECS: u64 = 20 * 60;
pub const DEFAULT_LEASE_DURATION: Duration = Duration::from_secs(DEFAULT_LEASE_DURATION_SECS);

pub trait Clock {
    /// Returns the current canonical UTC timestamp.
    ///
    /// # Errors
    /// Returns [`ClaimError::Clock`] if the clock cannot produce a valid RFC 3339 UTC timestamp.
    fn now(&self) -> Result<Timestamp, ClaimError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Result<Timestamp, ClaimError> {
        agent_supervisor_domain::now_utc_timestamp_precise()
            .map_err(|error| map_clock_error(&error))
    }
}

#[derive(Debug)]
pub struct ManualClock {
    current: Mutex<Timestamp>,
}

impl ManualClock {
    #[must_use]
    pub const fn new(initial: Timestamp) -> Self {
        Self {
            current: Mutex::new(initial),
        }
    }

    /// Replaces the simulated clock's current timestamp.
    ///
    /// # Errors
    /// Returns [`ClaimError::Clock`] if the internal clock mutex is poisoned.
    pub fn set(&self, at: Timestamp) -> Result<(), ClaimError> {
        let mut guard = self.current.lock().map_err(|_| ClaimError::Clock {
            reason: "simulated clock lock is poisoned",
        })?;
        *guard = at;
        drop(guard);
        Ok(())
    }

    /// Advances the simulated clock by `delta` and returns the new timestamp.
    ///
    /// # Errors
    /// Returns [`ClaimError::Clock`] if the lock is poisoned or the resulting timestamp overflows.
    pub fn advance(&self, delta: Duration) -> Result<Timestamp, ClaimError> {
        let mut guard = self.current.lock().map_err(|_| ClaimError::Clock {
            reason: "simulated clock lock is poisoned",
        })?;
        let next = add_duration(&guard, delta)?;
        *guard = next.clone();
        drop(guard);
        Ok(next)
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Result<Timestamp, ClaimError> {
        self.current
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| ClaimError::Clock {
                reason: "simulated clock lock is poisoned",
            })
    }
}

/// Adds a non-negative `delta` to a canonical UTC [`Timestamp`].
///
/// # Errors
/// Returns [`ClaimError::Clock`] if the timestamp cannot be decomposed or the result exceeds
/// `9999-12-31T23:59:59.999999999Z`.
pub fn add_duration(timestamp: &Timestamp, delta: Duration) -> Result<Timestamp, ClaimError> {
    agent_supervisor_domain::add_duration(timestamp, delta).map_err(|error| map_clock_error(&error))
}

#[must_use]
pub fn elapsed_seconds(start: &Timestamp, end: &Timestamp) -> Option<u64> {
    agent_supervisor_domain::elapsed_seconds(start, end)
}

const fn map_clock_error(error: &ValidationError) -> ClaimError {
    match error {
        ValidationError::InvalidField { reason, .. }
        | ValidationError::InvalidEventId { reason }
        | ValidationError::InvalidCombination { reason } => ClaimError::Clock { reason },
        ValidationError::DuplicateIdentifier { .. }
        | ValidationError::UnsupportedSchemaVersion { .. }
        | ValidationError::AdapterSourceMismatch { .. }
        | ValidationError::ConflictingPartialError { .. } => ClaimError::Clock {
            reason: "formatted timestamp failed RFC 3339 validation",
        },
    }
}
