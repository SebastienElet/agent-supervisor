use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Serialize};

use crate::{
    route::CodexbarRunner,
    state::Timestamp,
    store::{DecisionStatus, MachineState},
};

use super::{
    BudgetError, BudgetPolicy, GrokBotUsageProbe,
    calendar::{
        InstantKey, LocalDayInfo, local_day_info, next_week_monday_midnight_utc,
        next_working_day_midnight_utc, parse_instant,
    },
    usage::read_grok_bot_usage,
};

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
        grok_bot_used_percent: f64,
        grok_bot_limit_percent: f64,
    },
    Block(BudgetDeferral),
}

/// Evaluates whether an autonomous wake-up is allowed under the personal weekly/daily budget and
/// the global 85% Grok Bot usage guard.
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
    let now_inst = parse_instant(now)?;
    let timezone = policy.timezone();
    let now_day = local_day_info(now_inst, timezone)?;
    let counters = compute_budget_counters(now, now_inst, now_day, wakeup_history, policy)?;
    let grok_bot_limit_percent = policy.max_grok_bot_usage_percent();

    let grok_bot_used_percent = match resolve_grok_bot_usage(grok_bot_usage) {
        Ok(percent) => percent,
        Err(detail) => {
            return Ok(block_gate(
                BudgetBlockReason::GrokBotUsageUnknown,
                detail,
                counters,
                None,
                grok_bot_limit_percent,
                None,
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
            None,
        ));
    }

    if !now_day.is_working_day() {
        let next_reset = (counters.weekly_cap > 0)
            .then(|| next_working_day_midnight_utc(now_day, timezone))
            .transpose()?;
        return Ok(block_gate(
            BudgetBlockReason::NonWorkingDay,
            "autonomous wake-ups are restricted to working days (Monday-Friday)".to_owned(),
            counters,
            Some(grok_bot_used_percent),
            grok_bot_limit_percent,
            next_reset,
        ));
    }

    if counters.wakeups_this_week >= counters.weekly_cap {
        let next_reset = (counters.weekly_cap > 0)
            .then(|| next_week_monday_midnight_utc(now_day, timezone))
            .transpose()?;
        return Ok(block_gate(
            BudgetBlockReason::WeeklyBudgetExhausted,
            format!(
                "weekly wake-up budget exhausted ({}/{} wake-ups, strict limit < {}%)",
                counters.wakeups_this_week,
                counters.weekly_cap,
                policy.weekly_budget_limit().as_f64()
            ),
            counters,
            Some(grok_bot_used_percent),
            grok_bot_limit_percent,
            next_reset,
        ));
    }

    if counters.wakeups_today >= counters.daily_cap {
        let next_reset = next_working_day_midnight_utc(now_day, timezone)?;
        return Ok(block_gate(
            BudgetBlockReason::DailyBudgetExhausted,
            format!(
                "daily working-day wake-up budget exhausted ({}/{} wake-ups today)",
                counters.wakeups_today, counters.daily_cap
            ),
            counters,
            Some(grok_bot_used_percent),
            grok_bot_limit_percent,
            Some(next_reset),
        ));
    }

    Ok(BudgetGate::Allow {
        counters,
        grok_bot_used_percent,
        grok_bot_limit_percent,
    })
}

/// Evaluates the budget gate against persisted wake-up history in [`MachineState`] and live
/// `codexbar` `cursor-grok-bot` usage.
///
/// # Errors
/// Returns [`BudgetError`] if persisted timestamps cannot be decomposed or exceed `now`.
pub fn evaluate_state_budget_gate(
    state: &MachineState,
    now: &Timestamp,
    codexbar: &dyn CodexbarRunner,
    policy: &BudgetPolicy,
) -> Result<BudgetGate, BudgetError> {
    let mut history = Vec::new();
    for decision in state.decisions().iter().chain(state.history().iter()) {
        for transition in decision.transitions() {
            if transition.to() == DecisionStatus::Sent {
                history.push(transition.at().clone());
            }
        }
    }
    let probe = read_grok_bot_usage(codexbar);
    evaluate_budget_gate(now, &history, &probe, policy)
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
        let inst = parse_instant(stamp)?;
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
        let day = local_day_info(inst, timezone)?;
        if day.week_start_days == now_day.week_start_days {
            wakeups_this_week = wakeups_this_week.saturating_add(1);
            if day.local_days == now_day.local_days {
                wakeups_today = wakeups_today.saturating_add(1);
            }
        }
    }

    let caps = policy.compute_caps();
    let remaining_this_week = caps.weekly_cap.saturating_sub(wakeups_this_week);
    let remaining_today = if now_day.is_working_day() {
        caps.daily_cap
            .saturating_sub(wakeups_today)
            .min(remaining_this_week)
    } else {
        0
    };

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
    next_budget_reset_at: Option<Timestamp>,
) -> BudgetGate {
    BudgetGate::Block(BudgetDeferral {
        reason,
        detail,
        counters,
        grok_bot_used_percent,
        grok_bot_limit_percent,
        next_budget_reset_at,
    })
}
