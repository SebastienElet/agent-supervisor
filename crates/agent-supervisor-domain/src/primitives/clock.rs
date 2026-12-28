use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ValidationError;

use super::Timestamp;

const SECONDS_PER_DAY: i64 = 86_400;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_MINUTE: i64 = 60;
const NANOS_PER_SECOND: u32 = 1_000_000_000;

const fn clock_error(reason: &'static str) -> ValidationError {
    ValidationError::InvalidField {
        field: "timestamp",
        reason,
    }
}

/// Returns the current system UTC time as a canonical RFC 3339 [`Timestamp`] (whole seconds).
///
/// # Errors
/// Returns [`ValidationError`] if the system clock precedes the Unix epoch or exceeds year 9999.
pub fn now_utc_timestamp() -> Result<Timestamp, ValidationError> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| clock_error("system clock precedes Unix epoch"))?;
    timestamp_from_unix_secs(elapsed.as_secs())
}

/// Returns the current system UTC time as a canonical RFC 3339 [`Timestamp`] with subsecond
/// precision when non-zero.
///
/// # Errors
/// Returns [`ValidationError`] if the system clock precedes the Unix epoch or overflows.
pub fn now_utc_timestamp_precise() -> Result<Timestamp, ValidationError> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| clock_error("system clock is before Unix epoch"))?;
    let secs = i64::try_from(elapsed.as_secs())
        .map_err(|_| clock_error("system clock seconds overflow i64"))?;
    timestamp_from_unix(secs, elapsed.subsec_nanos())
}

/// Converts Unix epoch seconds into a canonical UTC RFC 3339 [`Timestamp`].
///
/// # Errors
/// Returns [`ValidationError`] if the timestamp falls outside the `0000..=9999` year range.
pub fn timestamp_from_unix_secs(unix_secs: u64) -> Result<Timestamp, ValidationError> {
    let secs =
        i64::try_from(unix_secs).map_err(|_| clock_error("unix timestamp seconds overflow i64"))?;
    timestamp_from_unix(secs, 0)
}

/// Converts signed Unix seconds and nanoseconds into a canonical UTC RFC 3339 [`Timestamp`].
///
/// # Errors
/// Returns [`ValidationError`] if `nanos >= 1_000_000_000` or the resulting year falls outside
/// `0000..=9999`.
pub fn timestamp_from_unix(secs: i64, nanos: u32) -> Result<Timestamp, ValidationError> {
    if nanos >= NANOS_PER_SECOND {
        return Err(clock_error("nanoseconds must be < 1_000_000_000"));
    }
    let days = secs.div_euclid(SECONDS_PER_DAY);
    let secs_of_day = secs.rem_euclid(SECONDS_PER_DAY);
    let hour = secs_of_day.div_euclid(SECONDS_PER_HOUR);
    let rem_hour = secs_of_day.rem_euclid(SECONDS_PER_HOUR);
    let minute = rem_hour.div_euclid(SECONDS_PER_MINUTE);
    let second = rem_hour.rem_euclid(SECONDS_PER_MINUTE);

    let (year, month, day) = civil_from_days(days)?;
    if !(0..=9999).contains(&year) {
        return Err(clock_error(
            "resulting timestamp year is outside 0000..=9999",
        ));
    }

    let formatted = if nanos == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        let frac = format!("{nanos:09}");
        let trimmed = frac.trim_end_matches('0');
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{trimmed}Z")
    };

    Timestamp::parse(formatted)
}

/// Adds a non-negative `delta` to a canonical UTC [`Timestamp`].
///
/// # Errors
/// Returns [`ValidationError`] if the resulting timestamp overflows or exceeds year `9999`.
pub fn add_duration(timestamp: &Timestamp, delta: Duration) -> Result<Timestamp, ValidationError> {
    let (base_secs, base_nanos) = timestamp_to_unix(timestamp)?;
    let delta_secs =
        i64::try_from(delta.as_secs()).map_err(|_| clock_error("duration seconds overflow i64"))?;
    let total_nanos = u64::from(base_nanos) + u64::from(delta.subsec_nanos());
    let carry_secs = i64::from(total_nanos >= u64::from(NANOS_PER_SECOND));
    let final_nanos = if carry_secs == 1 {
        u32::try_from(total_nanos - u64::from(NANOS_PER_SECOND))
            .map_err(|_| clock_error("nanosecond carry overflow"))?
    } else {
        u32::try_from(total_nanos).map_err(|_| clock_error("nanosecond sum overflow"))?
    };

    let final_secs = base_secs
        .checked_add(delta_secs)
        .and_then(|v| v.checked_add(carry_secs))
        .ok_or_else(|| clock_error("timestamp addition overflow"))?;

    timestamp_from_unix(final_secs, final_nanos)
}

/// Computes whole elapsed seconds between two timestamps, returning `None` if `end < start`.
#[must_use]
pub fn elapsed_seconds(start: &Timestamp, end: &Timestamp) -> Option<u64> {
    let (start_secs, start_nanos) = timestamp_to_unix(start).ok()?;
    let (end_secs, end_nanos) = timestamp_to_unix(end).ok()?;
    let seconds = end_secs
        .checked_sub(start_secs)?
        .checked_sub(i64::from(end_nanos < start_nanos))?;
    u64::try_from(seconds).ok()
}

/// Converts a canonical UTC [`Timestamp`] into signed Unix seconds and nanoseconds.
///
/// # Errors
/// Returns [`ValidationError`] if the Unix seconds representation overflows `i64`.
pub fn timestamp_to_unix(timestamp: &Timestamp) -> Result<(i64, u32), ValidationError> {
    let (year, month, day, hour, minute, second, nanos) = timestamp.instant().components();
    let days = days_from_civil(i64::from(year), month, day);
    let secs = days
        .checked_mul(SECONDS_PER_DAY)
        .and_then(|v| v.checked_add(i64::from(hour) * SECONDS_PER_HOUR))
        .and_then(|v| v.checked_add(i64::from(minute) * SECONDS_PER_MINUTE))
        .and_then(|v| v.checked_add(i64::from(second)))
        .ok_or_else(|| clock_error("unix seconds overflow"))?;
    Ok((secs, nanos))
}

#[must_use]
pub fn days_from_civil(year: i64, month: u8, day: u8) -> i64 {
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = adjusted_year.div_euclid(400);
    let yoe = adjusted_year - era * 400;
    let adjusted_month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let doy = (153 * adjusted_month + 2).div_euclid(5) + i64::from(day) - 1;
    let doe = yoe * 365 + yoe.div_euclid(4) - yoe.div_euclid(100) + doy;
    era * 146_097 + doe - 719_468
}

/// Converts days since the Unix epoch into a proleptic Gregorian `(year, month, day)` triple.
///
/// # Errors
/// Returns [`ValidationError`] if the day count overflows `i64` or month/day fall outside `u8`.
pub fn civil_from_days(days_since_epoch: i64) -> Result<(i64, u8, u8), ValidationError> {
    let shifted = days_since_epoch
        .checked_add(719_468)
        .ok_or_else(|| clock_error("day count overflow"))?;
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
    let month = u8::try_from(m).map_err(|_| clock_error("month out of u8 range"))?;
    let day = u8::try_from(d).map_err(|_| clock_error("day out of u8 range"))?;
    Ok((year, month, day))
}
