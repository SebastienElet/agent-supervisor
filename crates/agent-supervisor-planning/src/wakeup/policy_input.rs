use std::time::Duration;

use serde::Deserialize;

use super::{PlanningError, UtcOffset, WakeupPolicy, WindowTimezone};

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct WakeupPolicyInput {
    min_interval: Duration,
    hourly_window: Duration,
    max_wakeups_per_hour: usize,
    window_start_hour: Option<u8>,
    window_end_hour: Option<u8>,
    timezone: WindowTimezone,
}

impl Default for WakeupPolicyInput {
    fn default() -> Self {
        let policy = WakeupPolicy::default();
        Self {
            min_interval: policy.min_interval,
            hourly_window: policy.hourly_window,
            max_wakeups_per_hour: policy.max_wakeups_per_hour,
            window_start_hour: None,
            window_end_hour: None,
            timezone: policy.timezone,
        }
    }
}

impl TryFrom<WakeupPolicyInput> for WakeupPolicy {
    type Error = PlanningError;

    fn try_from(input: WakeupPolicyInput) -> Result<Self, Self::Error> {
        let policy = Self::default()
            .with_min_interval(input.min_interval)?
            .with_hourly_window(input.hourly_window)?
            .with_max_wakeups_per_hour(input.max_wakeups_per_hour)?
            .with_timezone(input.timezone);
        match (input.window_start_hour, input.window_end_hour) {
            (None, None) => Ok(policy),
            (Some(start), Some(end)) => policy.with_weekday_hours(start, end),
            _ => Err(PlanningError::InvalidConfig {
                reason: "window_start_hour and window_end_hour must be set together",
            }),
        }
    }
}

impl TryFrom<i16> for UtcOffset {
    type Error = PlanningError;

    fn try_from(minutes: i16) -> Result<Self, Self::Error> {
        Self::from_minutes(minutes)
    }
}
