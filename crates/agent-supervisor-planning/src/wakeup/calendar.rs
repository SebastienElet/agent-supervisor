use agent_supervisor_domain::Timestamp;

use crate::calendar::{
    InstantKey, SECONDS_PER_HOUR, local_day_and_secs, parse_instant, weekday_from_unix_days,
};

use super::{PlanningError, WakeupPolicy, calendar_error};

/// Checks whether `at` falls inside the configured weekday active hours window.
///
/// # Errors
/// Returns [`PlanningError::InvalidConfig`] if `at` cannot be decomposed.
pub fn is_within_weekday_window(
    at: &Timestamp,
    policy: &WakeupPolicy,
) -> Result<bool, PlanningError> {
    let inst = parse_instant(at).map_err(calendar_error)?;
    is_in_window_instant(inst, policy)
}

pub(super) fn is_in_window_instant(
    inst: InstantKey,
    policy: &WakeupPolicy,
) -> Result<bool, PlanningError> {
    Ok(align_instant_to_window(inst, policy)? == inst)
}

pub(super) fn align_instant_to_window(
    inst: InstantKey,
    policy: &WakeupPolicy,
) -> Result<InstantKey, PlanningError> {
    let Some(hours) = policy.weekday_hours else {
        return Ok(inst);
    };
    let (local_days, secs_of_day) =
        local_day_and_secs(inst, policy.timezone).map_err(calendar_error)?;
    let weekday = weekday_from_unix_days(local_days);
    let start_secs = i64::from(hours.window_start_hour) * SECONDS_PER_HOUR;
    let end_secs = i64::from(hours.window_end_hour) * SECONDS_PER_HOUR;

    if weekday <= 4 && secs_of_day >= start_secs && secs_of_day < end_secs {
        return Ok(inst);
    }

    let target_local_days = if weekday <= 4 && secs_of_day < start_secs {
        local_days
    } else if weekday == 4 {
        local_days + 3
    } else if weekday == 5 {
        local_days + 2
    } else {
        local_days + 1
    };

    let utc_secs = policy
        .timezone
        .local_weekday_wall_to_utc(target_local_days, start_secs)?;
    Ok(InstantKey {
        secs: utc_secs,
        nanos: 0,
    })
}
