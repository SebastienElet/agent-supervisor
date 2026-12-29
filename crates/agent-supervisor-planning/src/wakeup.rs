mod calendar;
mod gate;
mod policy_input;

pub use calendar::is_within_weekday_window;
pub use gate::{
    WakeupBlockReason, WakeupDeferral, WakeupGate, distinct_wakeup_timestamps, evaluate_wakeup_gate,
};

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{
    PlanningError,
    calendar::{
        CET_OFFSET_SECS, SECONDS_PER_DAY, SECONDS_PER_MINUTE, europe_paris_offset_secs_at_utc,
    },
};

pub const DEFAULT_DEBOUNCE_INTERVAL_SECS: u64 = 10 * 60;
pub const DEFAULT_DEBOUNCE_INTERVAL: Duration = Duration::from_secs(DEFAULT_DEBOUNCE_INTERVAL_SECS);
pub const DEFAULT_HOURLY_WINDOW_SECS: u64 = 60 * 60;
pub const DEFAULT_HOURLY_WINDOW: Duration = Duration::from_secs(DEFAULT_HOURLY_WINDOW_SECS);
pub const DEFAULT_MAX_WAKEUPS_PER_HOUR: usize = 4;

const MIN_UTC_OFFSET_MINUTES: i16 = -14 * 60;
const MAX_UTC_OFFSET_MINUTES: i16 = 14 * 60;

const fn calendar_error(reason: &'static str) -> PlanningError {
    PlanningError::InvalidConfig { reason }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "i16")]
pub struct UtcOffset(i16);

impl UtcOffset {
    /// Creates a validated fixed UTC offset in minutes (`-840..=840`, i.e. `-14:00..=+14:00`).
    ///
    /// # Errors
    /// Returns [`PlanningError::InvalidConfig`] if `minutes` is outside `-840..=840`.
    pub const fn from_minutes(minutes: i16) -> Result<Self, PlanningError> {
        if minutes < MIN_UTC_OFFSET_MINUTES || minutes > MAX_UTC_OFFSET_MINUTES {
            return Err(PlanningError::InvalidConfig {
                reason: "UTC offset minutes must be within -840..=840",
            });
        }
        Ok(Self(minutes))
    }

    #[must_use]
    pub const fn as_minutes(self) -> i16 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WindowTimezone {
    #[default]
    Utc,
    Fixed(UtcOffset),
    EuropeParis,
}

impl WindowTimezone {
    pub(crate) fn offset_secs_at_utc(self, unix_secs: i64) -> i64 {
        match self {
            Self::Utc => 0,
            Self::Fixed(offset) => i64::from(offset.as_minutes()) * SECONDS_PER_MINUTE,
            Self::EuropeParis => europe_paris_offset_secs_at_utc(unix_secs),
        }
    }

    fn local_weekday_wall_to_utc(
        self,
        local_days: i64,
        secs_of_day: i64,
    ) -> Result<i64, PlanningError> {
        let local_wall = local_days
            .checked_mul(SECONDS_PER_DAY)
            .and_then(|v| v.checked_add(secs_of_day))
            .ok_or(PlanningError::InvalidConfig {
                reason: "window timestamp seconds overflow",
            })?;
        let offset = match self {
            Self::Utc => 0,
            Self::Fixed(fixed) => i64::from(fixed.as_minutes()) * SECONDS_PER_MINUTE,
            Self::EuropeParis => {
                let cet_guess = local_wall.checked_sub(CET_OFFSET_SECS).ok_or(
                    PlanningError::InvalidConfig {
                        reason: "window timestamp underflow",
                    },
                )?;
                europe_paris_offset_secs_at_utc(cet_guess)
            }
        };
        local_wall
            .checked_sub(offset)
            .ok_or(PlanningError::InvalidConfig {
                reason: "window UTC conversion overflow",
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct WeekdayHours {
    window_start_hour: u8,
    window_end_hour: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "policy_input::WakeupPolicyInput")]
pub struct WakeupPolicy {
    min_interval: Duration,
    hourly_window: Duration,
    max_wakeups_per_hour: usize,
    #[serde(flatten)]
    weekday_hours: Option<WeekdayHours>,
    timezone: WindowTimezone,
}

impl Default for WakeupPolicy {
    fn default() -> Self {
        Self {
            min_interval: DEFAULT_DEBOUNCE_INTERVAL,
            hourly_window: DEFAULT_HOURLY_WINDOW,
            max_wakeups_per_hour: DEFAULT_MAX_WAKEUPS_PER_HOUR,
            weekday_hours: None,
            timezone: WindowTimezone::Utc,
        }
    }
}

impl WakeupPolicy {
    /// Validates and constructs a [`WakeupPolicy`].
    ///
    /// # Errors
    /// Returns [`PlanningError::InvalidConfig`] if any threshold or hour bound is invalid.
    pub fn new(
        min_interval: Duration,
        hourly_window: Duration,
        max_wakeups_per_hour: usize,
        window_start_hour: u8,
        window_end_hour: u8,
        timezone: WindowTimezone,
    ) -> Result<Self, PlanningError> {
        Self::default()
            .with_min_interval(min_interval)?
            .with_hourly_window(hourly_window)?
            .with_max_wakeups_per_hour(max_wakeups_per_hour)?
            .with_timezone(timezone)
            .with_weekday_hours(window_start_hour, window_end_hour)
    }

    /// Returns a copy with a validated minimum debounce interval between wake-ups.
    ///
    /// # Errors
    /// Returns [`PlanningError::InvalidConfig`] if `min_interval` overflows `i64` seconds.
    pub fn with_min_interval(self, min_interval: Duration) -> Result<Self, PlanningError> {
        if i64::try_from(min_interval.as_secs()).is_err() {
            return Err(PlanningError::InvalidConfig {
                reason: "debounce min_interval overflows i64 seconds",
            });
        }
        Ok(Self {
            min_interval,
            ..self
        })
    }

    #[must_use]
    pub const fn without_debounce(self) -> Self {
        Self {
            min_interval: Duration::ZERO,
            ..self
        }
    }

    /// Returns a copy with a validated rolling-window wake-up cap.
    ///
    /// # Errors
    /// Returns [`PlanningError::InvalidConfig`] if `max_wakeups_per_hour` is `0`.
    pub const fn with_max_wakeups_per_hour(
        self,
        max_wakeups_per_hour: usize,
    ) -> Result<Self, PlanningError> {
        if max_wakeups_per_hour == 0 {
            return Err(PlanningError::InvalidConfig {
                reason: "max_wakeups_per_hour must be >= 1",
            });
        }
        Ok(Self {
            max_wakeups_per_hour,
            ..self
        })
    }

    /// Returns a copy with a validated rolling cap window duration.
    ///
    /// # Errors
    /// Returns [`PlanningError::InvalidConfig`] if `hourly_window` is zero or overflows `i64` seconds.
    pub fn with_hourly_window(self, hourly_window: Duration) -> Result<Self, PlanningError> {
        if hourly_window.is_zero() || i64::try_from(hourly_window.as_secs()).is_err() {
            return Err(PlanningError::InvalidConfig {
                reason: "hourly_window must be >= 1s and fit in i64 seconds",
            });
        }
        Ok(Self {
            hourly_window,
            ..self
        })
    }

    /// Returns a copy with validated weekday active hours (`[start_hour, end_hour)`).
    ///
    /// # Errors
    /// Returns [`PlanningError::InvalidConfig`] if `start_hour >= end_hour` or `end_hour > 24`.
    pub const fn with_weekday_hours(
        self,
        start_hour: u8,
        end_hour: u8,
    ) -> Result<Self, PlanningError> {
        if start_hour >= end_hour || end_hour > 24 {
            return Err(PlanningError::InvalidConfig {
                reason: "weekday window must satisfy 0 <= start_hour < end_hour <= 24",
            });
        }
        Ok(Self {
            weekday_hours: Some(WeekdayHours {
                window_start_hour: start_hour,
                window_end_hour: end_hour,
            }),
            ..self
        })
    }

    #[must_use]
    pub const fn with_timezone(mut self, timezone: WindowTimezone) -> Self {
        self.timezone = timezone;
        self
    }

    #[must_use]
    pub const fn min_interval(&self) -> Duration {
        self.min_interval
    }

    #[must_use]
    pub const fn hourly_window(&self) -> Duration {
        self.hourly_window
    }

    #[must_use]
    pub const fn max_wakeups_per_hour(&self) -> usize {
        self.max_wakeups_per_hour
    }

    #[must_use]
    pub fn window_start_hour(&self) -> Option<u8> {
        self.weekday_hours.map(|hours| hours.window_start_hour)
    }

    #[must_use]
    pub fn window_end_hour(&self) -> Option<u8> {
        self.weekday_hours.map(|hours| hours.window_end_hour)
    }

    #[must_use]
    pub const fn timezone(&self) -> WindowTimezone {
        self.timezone
    }
}
