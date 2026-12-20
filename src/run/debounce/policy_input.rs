use std::time::Duration;

use serde::Deserialize;

use super::{RunError, UtcOffset, WakeupPolicy, WindowTimezone};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WakeupPolicyInput {
    min_interval: Duration,
    hourly_window: Duration,
    max_wakeups_per_hour: usize,
    window_start_hour: u8,
    window_end_hour: u8,
    timezone: WindowTimezone,
}

impl TryFrom<WakeupPolicyInput> for WakeupPolicy {
    type Error = RunError;

    fn try_from(input: WakeupPolicyInput) -> Result<Self, Self::Error> {
        Self::new(
            input.min_interval,
            input.hourly_window,
            input.max_wakeups_per_hour,
            input.window_start_hour,
            input.window_end_hour,
            input.timezone,
        )
    }
}

impl TryFrom<i16> for UtcOffset {
    type Error = RunError;

    fn try_from(minutes: i16) -> Result<Self, Self::Error> {
        Self::from_minutes(minutes)
    }
}
