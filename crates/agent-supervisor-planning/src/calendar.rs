use std::time::Duration;

use agent_supervisor_domain::{
    Timestamp, ValidationError, civil_from_days, days_from_civil, timestamp_from_unix,
    timestamp_to_unix,
};

use crate::{PlanningError, wakeup::WindowTimezone};

pub(crate) const SECONDS_PER_DAY: i64 = 86_400;
pub(crate) const SECONDS_PER_HOUR: i64 = 3_600;
pub(crate) const SECONDS_PER_MINUTE: i64 = 60;
pub(crate) const NANOS_PER_SECOND: u32 = 1_000_000_000;
pub(crate) const CET_OFFSET_SECS: i64 = SECONDS_PER_HOUR;
const CEST_OFFSET_SECS: i64 = 2 * SECONDS_PER_HOUR;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct InstantKey {
    pub(crate) secs: i64,
    pub(crate) nanos: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalDayInfo {
    pub(crate) local_days: i64,
    pub(crate) week_start_days: i64,
}

pub(crate) fn local_day_and_secs(
    inst: InstantKey,
    timezone: WindowTimezone,
) -> Result<(i64, i64), &'static str> {
    let offset = timezone.offset_secs_at_utc(inst.secs);
    let local_secs = inst
        .secs
        .checked_add(offset)
        .ok_or("local timestamp seconds overflow")?;
    Ok((
        local_secs.div_euclid(SECONDS_PER_DAY),
        local_secs.rem_euclid(SECONDS_PER_DAY),
    ))
}

pub(crate) fn local_day_info(
    inst: InstantKey,
    timezone: WindowTimezone,
) -> Result<LocalDayInfo, &'static str> {
    let (local_days, _) = local_day_and_secs(inst, timezone)?;
    let weekday = weekday_from_unix_days(local_days);
    let week_start_days = local_days
        .checked_sub(weekday)
        .ok_or("week start day underflow")?;
    Ok(LocalDayInfo {
        local_days,
        week_start_days,
    })
}

pub(crate) const fn weekday_from_unix_days(unix_days: i64) -> i64 {
    (unix_days + 3).rem_euclid(7)
}

pub(crate) fn europe_paris_offset_secs_at_utc(unix_secs: i64) -> i64 {
    // EU Directive 2000/84/EC: CEST (UTC+2) runs from last Sunday of March 01:00 UTC
    // to last Sunday of October 01:00 UTC; CET (UTC+1) otherwise.
    let unix_days = unix_secs.div_euclid(SECONDS_PER_DAY);
    let Ok((year, _, _)) = civil_from_days(unix_days) else {
        return CET_OFFSET_SECS;
    };
    let dst_start_days = last_sunday_of_31_day_month(year, 3);
    let dst_end_days = last_sunday_of_31_day_month(year, 10);
    let dst_start_utc = dst_start_days * SECONDS_PER_DAY + SECONDS_PER_HOUR;
    let dst_end_utc = dst_end_days * SECONDS_PER_DAY + SECONDS_PER_HOUR;
    if unix_secs >= dst_start_utc && unix_secs < dst_end_utc {
        CEST_OFFSET_SECS
    } else {
        CET_OFFSET_SECS
    }
}

fn last_sunday_of_31_day_month(year: i64, month: u8) -> i64 {
    let day_31 = days_from_civil(year, month, 31);
    let weekday = weekday_from_unix_days(day_31);
    let days_since_sunday = (weekday + 1).rem_euclid(7);
    day_31 - days_since_sunday
}

pub(crate) fn add_duration(inst: InstantKey, delta: Duration) -> Result<InstantKey, &'static str> {
    let delta_secs = i64::try_from(delta.as_secs()).map_err(|_| "duration seconds overflow i64")?;
    let total_nanos = u64::from(inst.nanos) + u64::from(delta.subsec_nanos());
    let carry = i64::from(total_nanos >= u64::from(NANOS_PER_SECOND));
    let final_nanos_u64 = if carry == 1 {
        total_nanos - u64::from(NANOS_PER_SECOND)
    } else {
        total_nanos
    };
    let final_nanos = u32::try_from(final_nanos_u64).map_err(|_| "nanosecond addition overflow")?;
    let final_secs = inst
        .secs
        .checked_add(delta_secs)
        .and_then(|v| v.checked_add(carry))
        .ok_or("timestamp addition overflow")?;
    Ok(InstantKey {
        secs: final_secs,
        nanos: final_nanos,
    })
}

pub(crate) fn parse_instant(timestamp: &Timestamp) -> Result<InstantKey, &'static str> {
    let (secs, nanos) = timestamp_to_unix(timestamp).map_err(|_| "unix seconds overflow")?;
    Ok(InstantKey { secs, nanos })
}

pub(crate) fn format_instant(inst: InstantKey) -> Result<Timestamp, PlanningError> {
    timestamp_from_unix(inst.secs, inst.nanos).map_err(|err| {
        if let ValidationError::InvalidField { reason, .. } = err {
            PlanningError::InvalidConfig { reason }
        } else {
            PlanningError::Validation(err)
        }
    })
}
