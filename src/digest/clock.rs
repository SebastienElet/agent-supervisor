use std::time::{SystemTime, UNIX_EPOCH};

use crate::state::Timestamp;

use super::DigestError;

const SECS_PER_DAY: u64 = 86_400;
const SECS_PER_HOUR: u64 = 3_600;
const SECS_PER_MINUTE: u64 = 60;
const DAYS_PER_ERA: i64 = 146_097;
const UNIX_TO_CIVIL_OFFSET_DAYS: i64 = 719_468;

/// Returns the current system UTC time as a validated canonical RFC 3339 [`Timestamp`].
///
/// # Errors
/// Returns [`DigestError::Clock`] if the system clock precedes the Unix epoch or exceeds year 9999.
pub fn now_utc_timestamp() -> Result<Timestamp, DigestError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| DigestError::Clock {
            message: format!("system clock precedes Unix epoch: {err}"),
        })?;
    timestamp_from_unix_secs(duration.as_secs())
}

/// Converts Unix epoch seconds into a canonical UTC RFC 3339 [`Timestamp`].
///
/// # Errors
/// Returns [`DigestError::Clock`] if the timestamp falls outside the `0000..=9999` year range.
pub fn timestamp_from_unix_secs(unix_secs: u64) -> Result<Timestamp, DigestError> {
    let days_u64 = unix_secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = unix_secs.rem_euclid(SECS_PER_DAY);
    let hour = secs_of_day.div_euclid(SECS_PER_HOUR);
    let minute = secs_of_day
        .rem_euclid(SECS_PER_HOUR)
        .div_euclid(SECS_PER_MINUTE);
    let second = secs_of_day.rem_euclid(SECS_PER_MINUTE);

    let days = i64::try_from(days_u64).map_err(|_| DigestError::Clock {
        message: "unix timestamp days overflow i64".to_owned(),
    })?;
    let (year, month, day) = civil_from_days(days)?;

    let formatted = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z");
    Timestamp::parse(formatted).map_err(DigestError::Validation)
}

fn civil_from_days(unix_days: i64) -> Result<(u16, u8, u8), DigestError> {
    let z = unix_days
        .checked_add(UNIX_TO_CIVIL_OFFSET_DAYS)
        .ok_or_else(|| DigestError::Clock {
            message: "day count overflow".to_owned(),
        })?;
    let era = z.div_euclid(DAYS_PER_ERA);
    let doe = z.rem_euclid(DAYS_PER_ERA);
    let yoe = (doe - doe.div_euclid(1_460) + doe.div_euclid(36_524) - doe.div_euclid(146_096))
        .div_euclid(365);
    let year_raw = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe.div_euclid(4) - yoe.div_euclid(100));
    let mp = (5 * doy + 2).div_euclid(153);
    let day_raw = doy - (153 * mp + 2).div_euclid(5) + 1;
    let month_raw = if mp < 10 { mp + 3 } else { mp - 9 };
    let year_adj = if month_raw <= 2 {
        year_raw + 1
    } else {
        year_raw
    };

    let year = u16::try_from(year_adj)
        .ok()
        .filter(|&y| y <= 9_999)
        .ok_or_else(|| DigestError::Clock {
            message: format!("year {year_adj} is outside canonical 4-digit RFC 3339 range"),
        })?;
    let month = u8::try_from(month_raw).map_err(|_| DigestError::Clock {
        message: "month out of u8 range".to_owned(),
    })?;
    let day = u8::try_from(day_raw).map_err(|_| DigestError::Clock {
        message: "day out of u8 range".to_owned(),
    })?;
    Ok((year, month, day))
}
