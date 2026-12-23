use std::{
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::state::Timestamp;

use super::ClaimError;

pub const DEFAULT_LEASE_DURATION_SECS: u64 = 20 * 60;
pub const DEFAULT_LEASE_DURATION: Duration = Duration::from_secs(DEFAULT_LEASE_DURATION_SECS);

const SECONDS_PER_DAY: i64 = 86_400;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_MINUTE: i64 = 60;
const NANOS_PER_SECOND: u32 = 1_000_000_000;

pub trait Clock {
    /// Returns the current canonical UTC timestamp.
    ///
    /// # Errors
    /// Returns [`ClaimError::Clock`] if the clock cannot produce a valid RFC 3339 UTC timestamp.
    fn now(&self) -> Result<Timestamp, ClaimError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Result<Timestamp, ClaimError> {
        let elapsed =
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| ClaimError::Clock {
                    reason: "system clock is before Unix epoch",
                })?;
        let secs = i64::try_from(elapsed.as_secs()).map_err(|_| ClaimError::Clock {
            reason: "system clock seconds overflow i64",
        })?;
        timestamp_from_unix(secs, elapsed.subsec_nanos())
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
    /// Returns [`ClaimError::Clock`] if the internal clock mutex is poisoned.
    pub fn set(&self, at: Timestamp) -> Result<(), ClaimError> {
        let mut guard = self.current.lock().map_err(|_| ClaimError::Clock {
            reason: "simulated clock lock is poisoned",
        })?;
        *guard = at;
        drop(guard);
        Ok(())
    }

    /// Advances the simulated clock by `delta` and returns the new timestamp.
    ///
    /// # Errors
    /// Returns [`ClaimError::Clock`] if the lock is poisoned or the resulting timestamp overflows.
    pub fn advance(&self, delta: Duration) -> Result<Timestamp, ClaimError> {
        let mut guard = self.current.lock().map_err(|_| ClaimError::Clock {
            reason: "simulated clock lock is poisoned",
        })?;
        let next = add_duration(&guard, delta)?;
        *guard = next.clone();
        drop(guard);
        Ok(next)
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Result<Timestamp, ClaimError> {
        self.current
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| ClaimError::Clock {
                reason: "simulated clock lock is poisoned",
            })
    }
}

/// Adds a non-negative `delta` to a canonical UTC [`Timestamp`].
///
/// # Errors
/// Returns [`ClaimError::Clock`] if the timestamp cannot be decomposed or the result exceeds
/// `9999-12-31T23:59:59.999999999Z`.
pub fn add_duration(timestamp: &Timestamp, delta: Duration) -> Result<Timestamp, ClaimError> {
    let (base_secs, base_nanos) = timestamp_to_unix(timestamp)?;
    let delta_secs = i64::try_from(delta.as_secs()).map_err(|_| ClaimError::Clock {
        reason: "duration seconds overflow i64",
    })?;
    let total_nanos = u64::from(base_nanos) + u64::from(delta.subsec_nanos());
    let carry_secs = i64::from(total_nanos >= u64::from(NANOS_PER_SECOND));
    let final_nanos = if carry_secs == 1 {
        u32::try_from(total_nanos - u64::from(NANOS_PER_SECOND)).map_err(|_| ClaimError::Clock {
            reason: "nanosecond carry overflow",
        })?
    } else {
        u32::try_from(total_nanos).map_err(|_| ClaimError::Clock {
            reason: "nanosecond sum overflow",
        })?
    };

    let final_secs = base_secs
        .checked_add(delta_secs)
        .and_then(|v| v.checked_add(carry_secs))
        .ok_or(ClaimError::Clock {
            reason: "timestamp addition overflow",
        })?;

    timestamp_from_unix(final_secs, final_nanos)
}

#[must_use]
pub fn elapsed_seconds(start: &Timestamp, end: &Timestamp) -> Option<u64> {
    let (start_secs, start_nanos) = timestamp_to_unix(start).ok()?;
    let (end_secs, end_nanos) = timestamp_to_unix(end).ok()?;
    let seconds = end_secs
        .checked_sub(start_secs)?
        .checked_sub(i64::from(end_nanos < start_nanos))?;
    u64::try_from(seconds).ok()
}

fn timestamp_to_unix(timestamp: &Timestamp) -> Result<(i64, u32), ClaimError> {
    let raw = timestamp.as_str();
    let without_z = raw.strip_suffix('Z').ok_or(ClaimError::Clock {
        reason: "timestamp missing trailing Z",
    })?;
    let (date_part, time_and_frac) = without_z.split_once('T').ok_or(ClaimError::Clock {
        reason: "timestamp missing T separator",
    })?;
    let (time_part, frac_part) = match time_and_frac.split_once('.') {
        Some((t, f)) => (t, Some(f)),
        None => (time_and_frac, None),
    };

    let year = parse_u32_slice(date_part, 0, 4)?;
    let month = u8::try_from(parse_u32_slice(date_part, 5, 7)?).map_err(|_| ClaimError::Clock {
        reason: "month out of range",
    })?;
    let day = u8::try_from(parse_u32_slice(date_part, 8, 10)?).map_err(|_| ClaimError::Clock {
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
                    return Err(ClaimError::Clock {
                        reason: "invalid fractional seconds",
                    });
                }
                acc = acc
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(u32::from(b - b'0')))
                    .ok_or(ClaimError::Clock {
                        reason: "fractional seconds overflow",
                    })?;
            }
            for _ in frac.len()..9 {
                acc = acc.checked_mul(10).ok_or(ClaimError::Clock {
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
        .ok_or(ClaimError::Clock {
            reason: "unix seconds overflow",
        })?;

    Ok((secs, nanos))
}

fn timestamp_from_unix(secs: i64, nanos: u32) -> Result<Timestamp, ClaimError> {
    if nanos >= NANOS_PER_SECOND {
        return Err(ClaimError::Clock {
            reason: "nanoseconds must be < 1_000_000_000",
        });
    }
    let days = secs.div_euclid(SECONDS_PER_DAY);
    let secs_of_day = secs.rem_euclid(SECONDS_PER_DAY);
    let hour = secs_of_day.div_euclid(SECONDS_PER_HOUR);
    let rem_hour = secs_of_day.rem_euclid(SECONDS_PER_HOUR);
    let minute = rem_hour.div_euclid(SECONDS_PER_MINUTE);
    let second = rem_hour.rem_euclid(SECONDS_PER_MINUTE);

    let (year, month, day) = civil_from_days(days);
    if !(0..=9999).contains(&year) {
        return Err(ClaimError::Clock {
            reason: "resulting timestamp year is outside 0000..=9999",
        });
    }

    let formatted = if nanos == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        let frac = format!("{nanos:09}");
        let trimmed = frac.trim_end_matches('0');
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{trimmed}Z")
    };

    Timestamp::parse(formatted).map_err(|_| ClaimError::Clock {
        reason: "formatted timestamp failed RFC 3339 validation",
    })
}

fn parse_u32_slice(text: &str, start: usize, end: usize) -> Result<u32, ClaimError> {
    let slice = text.get(start..end).ok_or(ClaimError::Clock {
        reason: "unexpected timestamp slice bounds",
    })?;
    slice.parse::<u32>().map_err(|_| ClaimError::Clock {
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
