use super::{
    CEST_OFFSET_SECS, CET_OFFSET_SECS, InstantKey, NANOS_PER_SECOND, RunError, SECONDS_PER_DAY,
    SECONDS_PER_HOUR, SECONDS_PER_MINUTE, WakeupPolicy, WindowTimezone,
};
use crate::state::Timestamp;
use std::time::Duration;

/// Checks whether `at` falls inside the configured weekday active hours window.
///
/// # Errors
/// Returns [`RunError::InvalidConfig`] if `at` cannot be decomposed.
pub fn is_within_weekday_window(at: &Timestamp, policy: &WakeupPolicy) -> Result<bool, RunError> {
    let inst = parse_instant(at)?;
    is_in_window_instant(inst, policy)
}

pub(super) fn is_in_window_instant(
    inst: InstantKey,
    policy: &WakeupPolicy,
) -> Result<bool, RunError> {
    let (local_days, secs_of_day) = local_day_and_secs(inst, policy.timezone)?;
    let weekday = weekday_from_unix_days(local_days);
    if weekday > 4 {
        return Ok(false);
    }
    let start_secs = i64::from(policy.window_start_hour) * SECONDS_PER_HOUR;
    let end_secs = i64::from(policy.window_end_hour) * SECONDS_PER_HOUR;
    Ok(secs_of_day >= start_secs && secs_of_day < end_secs)
}

pub(super) fn align_instant_to_window(
    inst: InstantKey,
    policy: &WakeupPolicy,
) -> Result<InstantKey, RunError> {
    let (local_days, secs_of_day) = local_day_and_secs(inst, policy.timezone)?;
    let weekday = weekday_from_unix_days(local_days);
    let start_secs = i64::from(policy.window_start_hour) * SECONDS_PER_HOUR;
    let end_secs = i64::from(policy.window_end_hour) * SECONDS_PER_HOUR;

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

fn local_day_and_secs(inst: InstantKey, timezone: WindowTimezone) -> Result<(i64, i64), RunError> {
    let offset = timezone.offset_secs_at_utc(inst.secs);
    let local_secs = inst
        .secs
        .checked_add(offset)
        .ok_or(RunError::InvalidConfig {
            reason: "local timestamp seconds overflow",
        })?;
    Ok((
        local_secs.div_euclid(SECONDS_PER_DAY),
        local_secs.rem_euclid(SECONDS_PER_DAY),
    ))
}

const fn weekday_from_unix_days(unix_days: i64) -> i64 {
    (unix_days + 3).rem_euclid(7)
}

pub(super) fn europe_paris_offset_secs_at_utc(unix_secs: i64) -> i64 {
    // EU Directive 2000/84/EC: CEST (UTC+2) runs from last Sunday of March 01:00 UTC
    // to last Sunday of October 01:00 UTC; CET (UTC+1) otherwise.
    let unix_days = unix_secs.div_euclid(SECONDS_PER_DAY);
    let (year, _, _) = civil_from_days(unix_days);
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

pub(super) fn add_duration(inst: InstantKey, delta: Duration) -> Result<InstantKey, RunError> {
    let delta_secs = i64::try_from(delta.as_secs()).map_err(|_| RunError::InvalidConfig {
        reason: "duration seconds overflow i64",
    })?;
    let total_nanos = u64::from(inst.nanos) + u64::from(delta.subsec_nanos());
    let carry = i64::from(total_nanos >= u64::from(NANOS_PER_SECOND));
    let final_nanos_u64 = if carry == 1 {
        total_nanos - u64::from(NANOS_PER_SECOND)
    } else {
        total_nanos
    };
    let final_nanos = u32::try_from(final_nanos_u64).map_err(|_| RunError::InvalidConfig {
        reason: "nanosecond addition overflow",
    })?;
    let final_secs = inst
        .secs
        .checked_add(delta_secs)
        .and_then(|v| v.checked_add(carry))
        .ok_or(RunError::InvalidConfig {
            reason: "timestamp addition overflow",
        })?;
    Ok(InstantKey {
        secs: final_secs,
        nanos: final_nanos,
    })
}

pub(super) fn parse_instant(timestamp: &Timestamp) -> Result<InstantKey, RunError> {
    let raw = timestamp.as_str();
    let without_z = raw.strip_suffix('Z').ok_or(RunError::InvalidConfig {
        reason: "timestamp missing trailing Z",
    })?;
    let (date_part, time_and_frac) = without_z.split_once('T').ok_or(RunError::InvalidConfig {
        reason: "timestamp missing T separator",
    })?;
    let (time_part, frac_part) = match time_and_frac.split_once('.') {
        Some((t, f)) => (t, Some(f)),
        None => (time_and_frac, None),
    };

    let year = parse_u32_slice(date_part, 0, 4)?;
    let month =
        u8::try_from(parse_u32_slice(date_part, 5, 7)?).map_err(|_| RunError::InvalidConfig {
            reason: "month out of range",
        })?;
    let day =
        u8::try_from(parse_u32_slice(date_part, 8, 10)?).map_err(|_| RunError::InvalidConfig {
            reason: "day out of range",
        })?;
    let hour = parse_u32_slice(time_part, 0, 2)?;
    let minute = parse_u32_slice(time_part, 3, 5)?;
    let second = parse_u32_slice(time_part, 6, 8)?;

    let nanos = match frac_part {
        None => 0,
        Some(frac) => {
            let mut acc: u32 = 0;
            for b in frac.bytes() {
                if !b.is_ascii_digit() {
                    return Err(RunError::InvalidConfig {
                        reason: "invalid fractional seconds",
                    });
                }
                acc = acc
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(u32::from(b - b'0')))
                    .ok_or(RunError::InvalidConfig {
                        reason: "fractional seconds overflow",
                    })?;
            }
            for _ in frac.len()..9 {
                acc = acc.checked_mul(10).ok_or(RunError::InvalidConfig {
                    reason: "fractional seconds scaling overflow",
                })?;
            }
            acc
        }
    };

    let days = days_from_civil(i64::from(year), month, day);
    let secs = days
        .checked_mul(SECONDS_PER_DAY)
        .and_then(|v| v.checked_add(i64::from(hour) * SECONDS_PER_HOUR))
        .and_then(|v| v.checked_add(i64::from(minute) * SECONDS_PER_MINUTE))
        .and_then(|v| v.checked_add(i64::from(second)))
        .ok_or(RunError::InvalidConfig {
            reason: "unix seconds overflow",
        })?;
    Ok(InstantKey { secs, nanos })
}

pub(super) fn format_instant(inst: InstantKey) -> Result<Timestamp, RunError> {
    if inst.nanos >= NANOS_PER_SECOND {
        return Err(RunError::InvalidConfig {
            reason: "nanoseconds must be < 1_000_000_000",
        });
    }
    let days = inst.secs.div_euclid(SECONDS_PER_DAY);
    let secs_of_day = inst.secs.rem_euclid(SECONDS_PER_DAY);
    let hour = secs_of_day.div_euclid(SECONDS_PER_HOUR);
    let rem_hour = secs_of_day.rem_euclid(SECONDS_PER_HOUR);
    let minute = rem_hour.div_euclid(SECONDS_PER_MINUTE);
    let second = rem_hour.rem_euclid(SECONDS_PER_MINUTE);

    let (year, month, day) = civil_from_days(days);
    if !(0..=9999).contains(&year) {
        return Err(RunError::InvalidConfig {
            reason: "resulting timestamp year is outside 0000..=9999",
        });
    }

    let formatted = if inst.nanos == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        let frac = format!("{:09}", inst.nanos);
        let trimmed = frac.trim_end_matches('0');
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{trimmed}Z")
    };

    Timestamp::parse(formatted).map_err(RunError::Validation)
}

fn parse_u32_slice(text: &str, start: usize, end: usize) -> Result<u32, RunError> {
    let slice = text.get(start..end).ok_or(RunError::InvalidConfig {
        reason: "unexpected timestamp slice bounds",
    })?;
    slice.parse::<u32>().map_err(|_| RunError::InvalidConfig {
        reason: "invalid numeric component in timestamp",
    })
}

fn days_from_civil(year: i64, month: u8, day: u8) -> i64 {
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = adjusted_year.div_euclid(400);
    let yoe = adjusted_year - era * 400;
    let adjusted_month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let doy = (153 * adjusted_month + 2).div_euclid(5) + i64::from(day) - 1;
    let doe = yoe * 365 + yoe.div_euclid(4) - yoe.div_euclid(100) + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u8, u8) {
    let shifted = days_since_epoch + 719_468;
    let era = shifted.div_euclid(146_097);
    let doe = shifted - era * 146_097;
    let yoe = (doe - doe.div_euclid(1_460) + doe.div_euclid(36_524) - doe.div_euclid(146_096))
        .div_euclid(365);
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe.div_euclid(4) - yoe.div_euclid(100));
    let mp = (5 * doy + 2).div_euclid(153);
    let d = doy - (153 * mp + 2).div_euclid(5) + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    let month = u8::try_from(m).unwrap_or(0);
    let day = u8::try_from(d).unwrap_or(0);
    (year, month, day)
}
