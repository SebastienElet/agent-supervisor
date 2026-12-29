use std::{collections::BTreeMap, fmt};

use agent_supervisor_domain::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    PlanningError,
    calendar::{InstantKey, add_duration, format_instant, parse_instant},
};

use super::{
    WakeupPolicy,
    calendar::{align_instant_to_window, is_in_window_instant},
    calendar_error,
};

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

/// Deduplicates timestamps by instant and returns them in chronological order.
///
/// # Errors
/// Returns an error if a timestamp cannot be decomposed.
pub fn distinct_wakeup_timestamps<'a>(
    history: impl IntoIterator<Item = &'a Timestamp>,
) -> Result<Vec<Timestamp>, PlanningError> {
    let mut by_instant = BTreeMap::new();
    for stamp in history {
        by_instant
            .entry(parse_instant(stamp).map_err(calendar_error)?)
            .or_insert_with(|| stamp.clone());
    }
    Ok(by_instant.into_values().collect())
}

/// Evaluates whether a wake-up is allowed at `now` under `policy` given prior wake-up timestamps.
///
/// Enforces three independent guards:
/// 1. Optional weekday active window (`[window_start_hour, window_end_hour)` in `policy.timezone()`).
/// 2. Minimum debounce spacing (`policy.min_interval()`) since the most recent wake-up.
/// 3. Rolling hourly cap (`policy.max_wakeups_per_hour()` within `policy.hourly_window()`).
///
/// # Errors
/// Returns [`PlanningError::ClockRegression`] if any historical wake-up timestamp exceeds `now`, or
/// [`PlanningError::InvalidConfig`] if a timestamp overflows supported calendar bounds.
pub fn evaluate_wakeup_gate(
    now: &Timestamp,
    wakeup_history: &[Timestamp],
    policy: &WakeupPolicy,
) -> Result<WakeupGate, PlanningError> {
    let now_inst = parse_instant(now).map_err(calendar_error)?;
    let mut distinct: BTreeMap<InstantKey, Timestamp> = BTreeMap::new();
    for stamp in wakeup_history {
        let inst = parse_instant(stamp).map_err(calendar_error)?;
        if inst > now_inst {
            return Err(PlanningError::ClockRegression {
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
        let expires_at = add_duration(inst, policy.hourly_window()).map_err(calendar_error)?;
        if expires_at > now_inst {
            recent_instants.push((inst, expires_at));
        }
    }
    let wakeups_in_last_hour = recent_instants.len();

    let in_window = is_in_window_instant(now_inst, policy)?;
    let debounce_until = match last_wakeup {
        Some((last_inst, _)) => {
            let ready = add_duration(last_inst, policy.min_interval()).map_err(calendar_error)?;
            (now_inst < ready).then_some(ready)
        }
        None => None,
    };
    let hourly_cap_until = wakeups_in_last_hour
        .checked_sub(policy.max_wakeups_per_hour())
        .and_then(|blocking_index| recent_instants.get(blocking_index))
        .map(|&(_, expires_at)| expires_at);

    let reason = match (in_window, debounce_until, hourly_cap_until) {
        (false, _, _) => WakeupBlockReason::OutsideWindow,
        (true, Some(deb), Some(cap)) if cap >= deb => WakeupBlockReason::HourlyCap,
        (true, Some(_), _) => WakeupBlockReason::Debounce,
        (true, None, Some(_)) => WakeupBlockReason::HourlyCap,
        (true, None, None) => {
            return Ok(WakeupGate::Allow {
                wakeups_in_last_hour,
                hourly_cap: policy.max_wakeups_per_hour(),
                last_wakeup_at,
            });
        }
    };

    let earliest_rate_ready = debounce_until.max(hourly_cap_until).unwrap_or(now_inst);
    let next_allowed_inst = align_instant_to_window(earliest_rate_ready, policy)?;
    let next_allowed_at = format_instant(next_allowed_inst)?;

    Ok(WakeupGate::Defer(WakeupDeferral {
        reason,
        next_allowed_at,
        wakeups_in_last_hour,
        hourly_cap: policy.max_wakeups_per_hour(),
        last_wakeup_at,
    }))
}
