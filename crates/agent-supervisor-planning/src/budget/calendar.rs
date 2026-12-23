use crate::wakeup::WindowTimezone;
use agent_supervisor_domain::Timestamp;

use super::BudgetError;

const SECONDS_PER_DAY: i64 = 86_400;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_MINUTE: i64 = 60;
const CET_OFFSET_SECS: i64 = SECONDS_PER_HOUR;
const CEST_OFFSET_SECS: i64 = 2 * SECONDS_PER_HOUR;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstantKey {
    pub secs: i64,
    pub nanos: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDayInfo {
    pub local_days: i64,
    pub week_start_days: i64,
}

pub fn local_day_info(
    inst: InstantKey,
    timezone: WindowTimezone,
) -> Result<LocalDayInfo, BudgetError> {
    let offset = offset_secs_at_utc(timezone, inst.secs);
    let local_secs = inst
        .secs
        .checked_add(offset)
        .ok_or(BudgetError::InvalidConfig {
            reason: "local timestamp seconds overflow",
        })?;
    let local_days = local_secs.div_euclid(SECONDS_PER_DAY);
    let weekday = weekday_from_unix_days(local_days);
    let week_start_days = local_days
        .checked_sub(weekday)
        .ok_or(BudgetError::InvalidConfig {
            reason: "week start day underflow",
        })?;
    Ok(LocalDayInfo {
        local_days,
        week_start_days,
    })
}

fn offset_secs_at_utc(timezone: WindowTimezone, unix_secs: i64) -> i64 {
    match timezone {
        WindowTimezone::Utc => 0,
        WindowTimezone::Fixed(offset) => i64::from(offset.as_minutes()) * SECONDS_PER_MINUTE,
        WindowTimezone::EuropeParis => europe_paris_offset_secs_at_utc(unix_secs),
    }
}

const fn weekday_from_unix_days(unix_days: i64) -> i64 {
    (unix_days + 3).rem_euclid(7)
}

fn europe_paris_offset_secs_at_utc(unix_secs: i64) -> i64 {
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

pub fn parse_instant(timestamp: &Timestamp) -> Result<InstantKey, BudgetError> {
    let raw = timestamp.as_str();
    let without_z = raw.strip_suffix('Z').ok_or(BudgetError::InvalidConfig {
        reason: "timestamp missing trailing Z",
    })?;
    let (date_part, time_and_frac) =
        without_z
            .split_once('T')
            .ok_or(BudgetError::InvalidConfig {
                reason: "timestamp missing T separator",
            })?;
    let (time_part, frac_part) = match time_and_frac.split_once('.') {
        Some((t, f)) => (t, Some(f)),
        None => (time_and_frac, None),
    };

    let year = parse_u32_slice(date_part, 0, 4)?;
    let month = u8::try_from(parse_u32_slice(date_part, 5, 7)?).map_err(|_| {
        BudgetError::InvalidConfig {
            reason: "month out of range",
        }
    })?;
    let day = u8::try_from(parse_u32_slice(date_part, 8, 10)?).map_err(|_| {
        BudgetError::InvalidConfig {
            reason: "day out of range",
        }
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
                    return Err(BudgetError::InvalidConfig {
                        reason: "invalid fractional seconds",
                    });
                }
                acc = acc
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(u32::from(b - b'0')))
                    .ok_or(BudgetError::InvalidConfig {
                        reason: "fractional seconds overflow",
                    })?;
            }
            for _ in frac.len()..9 {
                acc = acc.checked_mul(10).ok_or(BudgetError::InvalidConfig {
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
        .ok_or(BudgetError::InvalidConfig {
            reason: "unix seconds overflow",
        })?;
    Ok(InstantKey { secs, nanos })
}

fn parse_u32_slice(text: &str, start: usize, end: usize) -> Result<u32, BudgetError> {
    let slice = text.get(start..end).ok_or(BudgetError::InvalidConfig {
        reason: "unexpected timestamp slice bounds",
    })?;
    slice
        .parse::<u32>()
        .map_err(|_| BudgetError::InvalidConfig {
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
