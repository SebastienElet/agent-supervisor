use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::Timestamp;

use crate::calendar::{InstantKey, LocalDayInfo, local_day_info, parse_instant};

use super::{BudgetError, BudgetPolicy, GrokBotUsageProbe};

const fn calendar_error(reason: &'static str) -> BudgetError {
    BudgetError::InvalidConfig { reason }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetBlockReason {
    GrokBotUsageUnknown,
    GrokBotUsageExceeded,
    NonWorkingDay,
    WeeklyBudgetExhausted,
    DailyBudgetExhausted,
}

impl BudgetBlockReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GrokBotUsageUnknown => "grok_bot_usage_unknown",
            Self::GrokBotUsageExceeded => "grok_bot_usage_exceeded",
            Self::NonWorkingDay => "non_working_day",
            Self::WeeklyBudgetExhausted => "weekly_budget_exhausted",
            Self::DailyBudgetExhausted => "daily_budget_exhausted",
        }
    }
}

impl fmt::Display for BudgetBlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BudgetCounters {
    pub wakeups_this_week: usize,
    pub weekly_cap: usize,
    pub wakeups_today: usize,
    pub daily_cap: usize,
    pub remaining_this_week: usize,
    pub remaining_today: usize,
    pub estimated_weekly_percent: f64,
    pub projected_next_wakeup_weekly_percent: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetDeferral {
    pub reason: BudgetBlockReason,
    pub detail: String,
    pub counters: BudgetCounters,
    pub grok_bot_used_percent: Option<f64>,
    pub grok_bot_limit_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_budget_reset_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BudgetGate {
    Allow {
        counters: BudgetCounters,
        grok_bot_used_percent: Option<f64>,
        grok_bot_limit_percent: Option<f64>,
    },
    Block(BudgetDeferral),
}

/// Evaluates whether an autonomous wake-up is allowed under the optional Grok Bot usage guard.
///
/// # Errors
/// Returns [`BudgetError::ClockRegression`] if any wake-up timestamp in `wakeup_history` is later
/// than `now`, or [`BudgetError::InvalidConfig`] / [`BudgetError::Validation`] if calendar
/// arithmetic overflows supported bounds.
pub fn evaluate_budget_gate(
    now: &Timestamp,
    wakeup_history: &[Timestamp],
    grok_bot_usage: &GrokBotUsageProbe,
    policy: &BudgetPolicy,
) -> Result<BudgetGate, BudgetError> {
    let now_inst = parse_instant(now).map_err(calendar_error)?;
    let now_day = local_day_info(now_inst, policy.timezone()).map_err(calendar_error)?;
    let counters = compute_budget_counters(now, now_inst, now_day, wakeup_history, policy)?;
    let Some(grok_bot_limit_percent) = policy.max_grok_bot_usage_percent() else {
        return Ok(BudgetGate::Allow {
            counters,
            grok_bot_used_percent: resolve_grok_bot_usage(grok_bot_usage).ok(),
            grok_bot_limit_percent: None,
        });
    };

    let grok_bot_used_percent = match resolve_grok_bot_usage(grok_bot_usage) {
        Ok(percent) => percent,
        Err(detail) => {
            return Ok(block_gate(
                BudgetBlockReason::GrokBotUsageUnknown,
                detail,
                counters,
                None,
                grok_bot_limit_percent,
            ));
        }
    };

    if grok_bot_used_percent >= grok_bot_limit_percent {
        return Ok(block_gate(
            BudgetBlockReason::GrokBotUsageExceeded,
            format!(
                "Grok Bot usage {grok_bot_used_percent}% reached or exceeded limit < {grok_bot_limit_percent}%"
            ),
            counters,
            Some(grok_bot_used_percent),
            grok_bot_limit_percent,
        ));
    }

    Ok(BudgetGate::Allow {
        counters,
        grok_bot_used_percent: Some(grok_bot_used_percent),
        grok_bot_limit_percent: Some(grok_bot_limit_percent),
    })
}

fn compute_budget_counters(
    now: &Timestamp,
    now_inst: InstantKey,
    now_day: LocalDayInfo,
    wakeup_history: &[Timestamp],
    policy: &BudgetPolicy,
) -> Result<BudgetCounters, BudgetError> {
    let timezone = policy.timezone();
    let mut distinct_instants: BTreeSet<InstantKey> = BTreeSet::new();
    for stamp in wakeup_history {
        let inst = parse_instant(stamp).map_err(calendar_error)?;
        if inst > now_inst {
            return Err(BudgetError::ClockRegression {
                previous: stamp.clone(),
                current: now.clone(),
            });
        }
        distinct_instants.insert(inst);
    }

    let mut wakeups_this_week: usize = 0;
    let mut wakeups_today: usize = 0;
    for inst in distinct_instants {
        let day = local_day_info(inst, timezone).map_err(calendar_error)?;
        if day.week_start_days == now_day.week_start_days {
            wakeups_this_week = wakeups_this_week.saturating_add(1);
            if day.local_days == now_day.local_days {
                wakeups_today = wakeups_today.saturating_add(1);
            }
        }
    }

    let caps = policy.compute_caps();
    let remaining_this_week = caps.weekly_cap.saturating_sub(wakeups_this_week);
    let remaining_today = caps
        .daily_cap
        .saturating_sub(wakeups_today)
        .min(remaining_this_week);

    Ok(BudgetCounters {
        wakeups_this_week,
        weekly_cap: caps.weekly_cap,
        wakeups_today,
        daily_cap: caps.daily_cap,
        remaining_this_week,
        remaining_today,
        estimated_weekly_percent: policy.projected_weekly_percent_for(wakeups_this_week),
        projected_next_wakeup_weekly_percent: policy
            .projected_weekly_percent_for(wakeups_this_week.saturating_add(1)),
    })
}

fn resolve_grok_bot_usage(probe: &GrokBotUsageProbe) -> Result<f64, String> {
    match probe {
        GrokBotUsageProbe::Unknown { reason } => {
            Err(format!("Grok Bot usage unavailable: {reason}"))
        }
        GrokBotUsageProbe::Available(reading) => {
            if !reading.used_percent.is_finite() || reading.used_percent < 0.0 {
                return Err(format!(
                    "invalid Grok Bot usage percentage: {}",
                    reading.used_percent
                ));
            }
            Ok(reading.used_percent)
        }
    }
}

const fn block_gate(
    reason: BudgetBlockReason,
    detail: String,
    counters: BudgetCounters,
    grok_bot_used_percent: Option<f64>,
    grok_bot_limit_percent: f64,
) -> BudgetGate {
    BudgetGate::Block(BudgetDeferral {
        reason,
        detail,
        counters,
        grok_bot_used_percent,
        grok_bot_limit_percent,
        next_budget_reset_at: None,
    })
}
