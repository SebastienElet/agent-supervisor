use std::{sync::Mutex, time::Duration};

use agent_supervisor_domain::{Timestamp, ValidationError, now_utc_timestamp_precise};

pub use agent_supervisor_domain::{add_duration, elapsed_seconds};

pub trait Clock {
    /// Returns the current canonical UTC timestamp.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the clock cannot produce a valid RFC 3339 UTC timestamp.
    fn now(&self) -> Result<Timestamp, ValidationError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Result<Timestamp, ValidationError> {
        now_utc_timestamp_precise()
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
    /// Returns [`ValidationError`] if the internal clock mutex is poisoned.
    pub fn set(&self, at: Timestamp) -> Result<(), ValidationError> {
        let mut guard = self
            .current
            .lock()
            .map_err(|_| ValidationError::InvalidField {
                field: "clock",
                reason: "simulated clock lock is poisoned",
            })?;
        *guard = at;
        drop(guard);
        Ok(())
    }

    /// Advances the simulated clock by `delta` and returns the new timestamp.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the lock is poisoned or the resulting timestamp overflows.
    pub fn advance(&self, delta: Duration) -> Result<Timestamp, ValidationError> {
        let mut guard = self
            .current
            .lock()
            .map_err(|_| ValidationError::InvalidField {
                field: "clock",
                reason: "simulated clock lock is poisoned",
            })?;
        let next = add_duration(&guard, delta)?;
        *guard = next.clone();
        drop(guard);
        Ok(next)
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Result<Timestamp, ValidationError> {
        self.current
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| ValidationError::InvalidField {
                field: "clock",
                reason: "simulated clock lock is poisoned",
            })
    }
}
