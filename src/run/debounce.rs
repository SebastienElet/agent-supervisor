mod policy_input;

use std::{collections::BTreeMap, fmt, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{
    state::Timestamp,
    store::{DecisionStatus, MachineState},
};

use super::RunError;

pub const DEFAULT_DEBOUNCE_INTERVAL_SECS: u64 = 10 * 60;
pub const DEFAULT_DEBOUNCE_INTERVAL: Duration = Duration::from_secs(DEFAULT_DEBOUNCE_INTERVAL_SECS);
pub const DEFAULT_HOURLY_WINDOW_SECS: u64 = 60 * 60;
pub const DEFAULT_HOURLY_WINDOW: Duration = Duration::from_secs(DEFAULT_HOURLY_WINDOW_SECS);
pub const DEFAULT_MAX_WAKEUPS_PER_HOUR: usize = 4;
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 2 * 60;
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS);
pub const DEFAULT_WINDOW_START_HOUR: u8 = 8;
pub const DEFAULT_WINDOW_END_HOUR: u8 = 18;

const MIN_UTC_OFFSET_MINUTES: i16 = -14 * 60;
const MAX_UTC_OFFSET_MINUTES: i16 = 14 * 60;
const SECONDS_PER_DAY: i64 = 86_400;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_MINUTE: i64 = 60;
const NANOS_PER_SECOND: u32 = 1_000_000_000;
const CET_OFFSET_SECS: i64 = SECONDS_PER_HOUR;
const CEST_OFFSET_SECS: i64 = 2 * SECONDS_PER_HOUR;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "i16")]
pub struct UtcOffset(i16);

impl UtcOffset {
    /// Creates a validated fixed UTC offset in minutes (`-840..=840`, i.e. `-14:00..=+14:00`).
    ///
    /// # Errors
    /// Returns [`RunError::InvalidConfig`] if `minutes` is outside `-840..=840`.
    pub const fn from_minutes(minutes: i16) -> Result<Self, RunError> {
        if minutes < MIN_UTC_OFFSET_MINUTES || minutes > MAX_UTC_OFFSET_MINUTES {
            return Err(RunError::InvalidConfig {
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
    fn offset_secs_at_utc(self, unix_secs: i64) -> i64 {
        match self {
            Self::Utc => 0,
            Self::Fixed(offset) => i64::from(offset.as_minutes()) * SECONDS_PER_MINUTE,
            Self::EuropeParis => europe_paris_offset_secs_at_utc(unix_secs),
        }
    }

    fn local_weekday_wall_to_utc(self, local_days: i64, secs_of_day: i64) -> Result<i64, RunError> {
        let local_wall = local_days
            .checked_mul(SECONDS_PER_DAY)
            .and_then(|v| v.checked_add(secs_of_day))
            .ok_or(RunError::InvalidConfig {
                reason: "window timestamp seconds overflow",
            })?;
        let offset = match self {
            Self::Utc => 0,
            Self::Fixed(fixed) => i64::from(fixed.as_minutes()) * SECONDS_PER_MINUTE,
            Self::EuropeParis => {
                let cet_guess =
                    local_wall
                        .checked_sub(CET_OFFSET_SECS)
                        .ok_or(RunError::InvalidConfig {
                            reason: "window timestamp underflow",
                        })?;
                europe_paris_offset_secs_at_utc(cet_guess)
            }
        };
        local_wall
            .checked_sub(offset)
            .ok_or(RunError::InvalidConfig {
                reason: "window UTC conversion overflow",
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "policy_input::WakeupPolicyInput")]
pub struct WakeupPolicy {
    min_interval: Duration,
    hourly_window: Duration,
    max_wakeups_per_hour: usize,
    window_start_hour: u8,
    window_end_hour: u8,
    timezone: WindowTimezone,
}

impl Default for WakeupPolicy {
    fn default() -> Self {
        Self {
            min_interval: DEFAULT_DEBOUNCE_INTERVAL,
            hourly_window: DEFAULT_HOURLY_WINDOW,
            max_wakeups_per_hour: DEFAULT_MAX_WAKEUPS_PER_HOUR,
            window_start_hour: DEFAULT_WINDOW_START_HOUR,
            window_end_hour: DEFAULT_WINDOW_END_HOUR,
            timezone: WindowTimezone::Utc,
        }
    }
}

impl WakeupPolicy {
    /// Validates and constructs a [`WakeupPolicy`].
    ///
    /// # Errors
    /// Returns [`RunError::InvalidConfig`] if any threshold or hour bound is invalid.
    pub fn new(
        min_interval: Duration,
        hourly_window: Duration,
        max_wakeups_per_hour: usize,
        window_start_hour: u8,
        window_end_hour: u8,
        timezone: WindowTimezone,
    ) -> Result<Self, RunError> {
        if i64::try_from(min_interval.as_secs()).is_err() {
            return Err(RunError::InvalidConfig {
                reason: "debounce min_interval overflows i64 seconds",
            });
        }
        if hourly_window.is_zero() || i64::try_from(hourly_window.as_secs()).is_err() {
            return Err(RunError::InvalidConfig {
                reason: "hourly_window must be >= 1s and fit in i64 seconds",
            });
        }
        if max_wakeups_per_hour == 0 {
            return Err(RunError::InvalidConfig {
                reason: "max_wakeups_per_hour must be >= 1",
            });
        }
        if window_start_hour >= window_end_hour || window_end_hour > 24 {
            return Err(RunError::InvalidConfig {
                reason: "weekday window must satisfy 0 <= start_hour < end_hour <= 24",
            });
        }
        Ok(Self {
            min_interval,
            hourly_window,
            max_wakeups_per_hour,
            window_start_hour,
            window_end_hour,
            timezone,
        })
    }

    /// Returns a copy with a validated minimum debounce interval between wake-ups.
    ///
    /// # Errors
    /// Returns [`RunError::InvalidConfig`] if `min_interval` overflows `i64` seconds.
    pub fn with_min_interval(self, min_interval: Duration) -> Result<Self, RunError> {
        Self::new(
            min_interval,
            self.hourly_window,
            self.max_wakeups_per_hour,
            self.window_start_hour,
            self.window_end_hour,
            self.timezone,
        )
    }

    /// Returns a copy with a validated rolling-window wake-up cap.
    ///
    /// # Errors
    /// Returns [`RunError::InvalidConfig`] if `max_wakeups_per_hour` is `0`.
    pub fn with_max_wakeups_per_hour(self, max_wakeups_per_hour: usize) -> Result<Self, RunError> {
        Self::new(
            self.min_interval,
            self.hourly_window,
            max_wakeups_per_hour,
            self.window_start_hour,
            self.window_end_hour,
            self.timezone,
        )
    }

    /// Returns a copy with a validated rolling cap window duration.
    ///
    /// # Errors
    /// Returns [`RunError::InvalidConfig`] if `hourly_window` is zero or overflows `i64` seconds.
    pub fn with_hourly_window(self, hourly_window: Duration) -> Result<Self, RunError> {
        Self::new(
            self.min_interval,
            hourly_window,
            self.max_wakeups_per_hour,
            self.window_start_hour,
            self.window_end_hour,
            self.timezone,
        )
    }

    /// Returns a copy with validated weekday active hours (`[start_hour, end_hour)`).
    ///
    /// # Errors
    /// Returns [`RunError::InvalidConfig`] if `start_hour >= end_hour` or `end_hour > 24`.
    pub fn with_weekday_hours(self, start_hour: u8, end_hour: u8) -> Result<Self, RunError> {
        Self::new(
            self.min_interval,
            self.hourly_window,
            self.max_wakeups_per_hour,
            start_hour,
            end_hour,
            self.timezone,
        )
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
    pub const fn window_start_hour(&self) -> u8 {
        self.window_start_hour
    }

    #[must_use]
    pub const fn window_end_hour(&self) -> u8 {
        self.window_end_hour
    }

    #[must_use]
    pub const fn timezone(&self) -> WindowTimezone {
        self.timezone
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeupBlockReason {
    OutsideWindow,
    Debounce,
    HourlyCap,
}

impl WakeupBlockReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OutsideWindow => "outside_window",
            Self::Debounce => "debounce",
            Self::HourlyCap => "hourly_cap",
        }
    }
}

impl fmt::Display for WakeupBlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeupDeferral {
    pub reason: WakeupBlockReason,
    pub next_allowed_at: Timestamp,
    pub wakeups_in_last_hour: usize,
    pub hourly_cap: usize,
    pub last_wakeup_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeupGate {
    Allow {
        wakeups_in_last_hour: usize,
        hourly_cap: usize,
        last_wakeup_at: Option<Timestamp>,
    },
    Defer(WakeupDeferral),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct InstantKey {
    secs: i64,
    nanos: u32,
}

/// Extracts distinct wake-up timestamps from persisted `sent` decision transitions, sorted
/// chronologically.
///
/// # Errors
/// Returns [`RunError::InvalidConfig`] if a persisted timestamp cannot be decomposed.
pub fn extract_wakeup_timestamps(state: &MachineState) -> Result<Vec<Timestamp>, RunError> {
    let mut by_instant: BTreeMap<InstantKey, Timestamp> = BTreeMap::new();
    for decision in state.decisions().iter().chain(state.history().iter()) {
        for transition in decision.transitions() {
            if transition.to() == DecisionStatus::Sent {
                let key = parse_instant(transition.at())?;
                by_instant
                    .entry(key)
                    .or_insert_with(|| transition.at().clone());
            }
        }
    }
    Ok(by_instant.into_values().collect())
}

/// Evaluates whether a wake-up is allowed at `now` under `policy` given prior wake-up timestamps.
///
/// Enforces three independent guards:
/// 1. Weekday active window (`[window_start_hour, window_end_hour)` in `policy.timezone()`).
/// 2. Minimum debounce spacing (`policy.min_interval()`) since the most recent wake-up.
/// 3. Rolling hourly cap (`policy.max_wakeups_per_hour()` within `policy.hourly_window()`).
///
/// # Errors
/// Returns [`RunError::ClockRegression`] if any historical wake-up timestamp exceeds `now`, or
/// [`RunError::InvalidConfig`] if a timestamp overflows supported calendar bounds.
pub fn evaluate_wakeup_gate(
    now: &Timestamp,
    wakeup_history: &[Timestamp],
    policy: &WakeupPolicy,
) -> Result<WakeupGate, RunError> {
    let now_inst = parse_instant(now)?;
    let mut distinct: BTreeMap<InstantKey, Timestamp> = BTreeMap::new();
    for stamp in wakeup_history {
        let inst = parse_instant(stamp)?;
        if inst > now_inst {
            return Err(RunError::ClockRegression {
                previous: stamp.clone(),
                current: now.clone(),
            });
        }
        distinct.entry(inst).or_insert_with(|| stamp.clone());
    }

    let last_wakeup = distinct
        .iter()
        .next_back()
        .map(|(&inst, ts)| (inst, ts.clone()));
    let last_wakeup_at = last_wakeup.as_ref().map(|(_, ts)| ts.clone());

    let mut recent_instants = Vec::new();
    for &inst in distinct.keys() {
        let expires_at = add_duration(inst, policy.hourly_window)?;
        if expires_at > now_inst {
            recent_instants.push((inst, expires_at));
        }
    }
    let wakeups_in_last_hour = recent_instants.len();

    let in_window = is_in_window_instant(now_inst, policy)?;
    let debounce_until = match last_wakeup {
        Some((last_inst, _)) => {
            let ready = add_duration(last_inst, policy.min_interval)?;
            (now_inst < ready).then_some(ready)
        }
        None => None,
    };
    let hourly_cap_until = if wakeups_in_last_hour >= policy.max_wakeups_per_hour {
        let blocking_index = wakeups_in_last_hour - policy.max_wakeups_per_hour;
        recent_instants
            .get(blocking_index)
            .map(|&(_, expires_at)| expires_at)
    } else {
        None
    };

    if in_window && debounce_until.is_none() && hourly_cap_until.is_none() {
        return Ok(WakeupGate::Allow {
            wakeups_in_last_hour,
            hourly_cap: policy.max_wakeups_per_hour,
            last_wakeup_at,
        });
    }

    let reason = if in_window {
        match (debounce_until, hourly_cap_until) {
            (Some(deb), Some(cap)) if cap >= deb => WakeupBlockReason::HourlyCap,
            (Some(_), _) => WakeupBlockReason::Debounce,
            (None, Some(_)) => WakeupBlockReason::HourlyCap,
            (None, None) => WakeupBlockReason::OutsideWindow,
        }
    } else {
        WakeupBlockReason::OutsideWindow
    };

    let mut earliest_rate_ready = now_inst;
    if let Some(deb) = debounce_until
        && deb > earliest_rate_ready
    {
        earliest_rate_ready = deb;
    }
    if let Some(cap) = hourly_cap_until
        && cap > earliest_rate_ready
    {
        earliest_rate_ready = cap;
    }

    let next_allowed_inst = align_instant_to_window(earliest_rate_ready, policy)?;
    let next_allowed_at = format_instant(next_allowed_inst)?;

    Ok(WakeupGate::Defer(WakeupDeferral {
        reason,
        next_allowed_at,
        wakeups_in_last_hour,
        hourly_cap: policy.max_wakeups_per_hour,
        last_wakeup_at,
    }))
}

/// Evaluates the wake-up gate directly against persisted state history.
///
/// # Errors
/// Returns [`RunError`] if state timestamps fail decomposition or exceed `now`.
pub fn evaluate_state_wakeup_gate(
    state: &MachineState,
    now: &Timestamp,
    policy: &WakeupPolicy,
) -> Result<WakeupGate, RunError> {
    let history = extract_wakeup_timestamps(state)?;
    evaluate_wakeup_gate(now, &history, policy)
}

/// Checks whether `at` falls inside the configured weekday active hours window.
///
/// # Errors
/// Returns [`RunError::InvalidConfig`] if `at` cannot be decomposed.
pub fn is_within_weekday_window(at: &Timestamp, policy: &WakeupPolicy) -> Result<bool, RunError> {
    let inst = parse_instant(at)?;
    is_in_window_instant(inst, policy)
}

fn is_in_window_instant(inst: InstantKey, policy: &WakeupPolicy) -> Result<bool, RunError> {
    let (local_days, secs_of_day) = local_day_and_secs(inst, policy.timezone)?;
    let weekday = weekday_from_unix_days(local_days);
    if weekday > 4 {
        return Ok(false);
    }
    let start_secs = i64::from(policy.window_start_hour) * SECONDS_PER_HOUR;
    let end_secs = i64::from(policy.window_end_hour) * SECONDS_PER_HOUR;
    Ok(secs_of_day >= start_secs && secs_of_day < end_secs)
}

fn align_instant_to_window(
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

fn add_duration(inst: InstantKey, delta: Duration) -> Result<InstantKey, RunError> {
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

fn parse_instant(timestamp: &Timestamp) -> Result<InstantKey, RunError> {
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

fn format_instant(inst: InstantKey) -> Result<Timestamp, RunError> {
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
