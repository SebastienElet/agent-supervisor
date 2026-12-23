use std::fmt;

use serde::{Deserialize, Serialize};

use crate::wakeup::WindowTimezone;

use super::BudgetError;

pub const MICRO_PERCENT_SCALE: u32 = 1_000_000;
pub const MAX_PERCENT_MICROS: u32 = 100 * MICRO_PERCENT_SCALE;
pub const WEEKLY_BUDGET_LIMIT_MICROS: u32 = 2 * MICRO_PERCENT_SCALE;
pub const WEEKLY_BUDGET_LIMIT_PERCENT: f64 = 2.0;
pub const MAX_GROK_BOT_USAGE_PERCENT_EXCLUSIVE: f64 = 85.0;
pub const PLAN_WAKEUP_COST_LOW_PERCENT: f64 = 0.04;
pub const PLAN_WAKEUP_COST_NOMINAL_PERCENT: f64 = 0.06;
pub const PLAN_WAKEUP_COST_HIGH_PERCENT: f64 = 0.09;
pub const DEFAULT_WORKING_DAYS_PER_WEEK: usize = 5;
pub const DEFAULT_DAILY_MORNING_REPORT_COST_PERCENT: f64 = 0.09;
pub const DEFAULT_WEEKLY_MORNING_REPORTS_COST_PERCENT: f64 = 0.45;

const LOW_ASSUMPTION_MICROS: u32 = 40_000;
const NOMINAL_ASSUMPTION_MICROS: u32 = 60_000;
const HIGH_ASSUMPTION_MICROS: u32 = 90_000;
const DEFAULT_WEEKLY_REPORTS_MICROS: u32 = 450_000;
const MAX_WORKING_DAYS_PER_WEEK: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Percent(u32);

impl Percent {
    /// Parses a finite percentage in `0.0..=100.0` at micro-percent (`1e-6%`) resolution.
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `value` is non-finite or outside `0.0..=100.0`.
    pub fn from_f64(value: f64) -> Result<Self, BudgetError> {
        if !value.is_finite() || value < 0.0 || value > 100.0 {
            return Err(BudgetError::InvalidConfig {
                reason: "percentage must be finite and within 0.0..=100.0",
            });
        }
        let formatted = format!("{value:.6}");
        let (whole_str, frac_str) =
            formatted
                .split_once('.')
                .ok_or(BudgetError::InvalidConfig {
                    reason: "failed to format percentage decimal representation",
                })?;
        let whole = whole_str
            .parse::<u32>()
            .map_err(|_| BudgetError::InvalidConfig {
                reason: "percentage integer part out of range",
            })?;
        let frac = frac_str
            .parse::<u32>()
            .map_err(|_| BudgetError::InvalidConfig {
                reason: "percentage fractional part out of range",
            })?;
        let micros = whole
            .checked_mul(MICRO_PERCENT_SCALE)
            .and_then(|base| base.checked_add(frac))
            .ok_or(BudgetError::InvalidConfig {
                reason: "percentage micro-percent conversion overflow",
            })?;
        Self::from_micro_percent(micros)
    }

    /// Constructs a validated percentage from exact micro-percents (`1_000_000 == 1.0%`).
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `micro_percent` exceeds `100_000_000`.
    pub const fn from_micro_percent(micro_percent: u32) -> Result<Self, BudgetError> {
        if micro_percent > MAX_PERCENT_MICROS {
            return Err(BudgetError::InvalidConfig {
                reason: "micro_percent must be <= 100_000_000 (100%)",
            });
        }
        Ok(Self(micro_percent))
    }

    #[must_use]
    pub const fn as_micro_percent(self) -> u32 {
        self.0
    }

    #[must_use]
    pub fn as_f64(self) -> f64 {
        f64::from(self.0) / f64::from(MICRO_PERCENT_SCALE)
    }
}

impl fmt::Display for Percent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.6}%", self.as_f64())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeupCostAssumption {
    Low,
    Nominal,
    High,
}

impl WakeupCostAssumption {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Nominal => "nominal",
            Self::High => "high",
        }
    }

    #[must_use]
    pub const fn as_percent(self) -> Percent {
        match self {
            Self::Low => Percent(LOW_ASSUMPTION_MICROS),
            Self::Nominal => Percent(NOMINAL_ASSUMPTION_MICROS),
            Self::High => Percent(HIGH_ASSUMPTION_MICROS),
        }
    }

    #[must_use]
    pub fn as_f64(self) -> f64 {
        self.as_percent().as_f64()
    }
}

impl fmt::Display for WakeupCostAssumption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BudgetCaps {
    pub weekly_cap: usize,
    pub daily_cap: usize,
    pub working_days_per_week: usize,
    pub weekly_budget_limit_percent: f64,
    pub weekly_morning_reports_cost_percent: f64,
    pub average_wakeup_cost_percent: f64,
    pub projected_weekly_max_percent: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetPolicy {
    weekly_budget_limit: Percent,
    weekly_morning_reports_cost: Percent,
    average_wakeup_cost: Percent,
    working_days_per_week: usize,
    max_grok_bot_usage_percent: f64,
    timezone: WindowTimezone,
}

impl Default for BudgetPolicy {
    fn default() -> Self {
        Self {
            weekly_budget_limit: Percent(WEEKLY_BUDGET_LIMIT_MICROS),
            weekly_morning_reports_cost: Percent(DEFAULT_WEEKLY_REPORTS_MICROS),
            average_wakeup_cost: WakeupCostAssumption::High.as_percent(),
            working_days_per_week: DEFAULT_WORKING_DAYS_PER_WEEK,
            max_grok_bot_usage_percent: MAX_GROK_BOT_USAGE_PERCENT_EXCLUSIVE,
            timezone: WindowTimezone::Utc,
        }
    }
}

impl BudgetPolicy {
    /// Validates and constructs a [`BudgetPolicy`].
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `average_wakeup_cost` is zero or if
    /// `working_days_per_week` is outside `1..=5`.
    pub const fn new(
        weekly_morning_reports_cost: Percent,
        average_wakeup_cost: Percent,
        working_days_per_week: usize,
        timezone: WindowTimezone,
    ) -> Result<Self, BudgetError> {
        if average_wakeup_cost.as_micro_percent() == 0 {
            return Err(BudgetError::InvalidConfig {
                reason: "average_wakeup_cost must be strictly positive (>= 0.000001%)",
            });
        }
        if working_days_per_week == 0 || working_days_per_week > MAX_WORKING_DAYS_PER_WEEK {
            return Err(BudgetError::InvalidConfig {
                reason: "working_days_per_week must be within 1..=5",
            });
        }
        Ok(Self {
            weekly_budget_limit: Percent(WEEKLY_BUDGET_LIMIT_MICROS),
            weekly_morning_reports_cost,
            average_wakeup_cost,
            working_days_per_week,
            max_grok_bot_usage_percent: MAX_GROK_BOT_USAGE_PERCENT_EXCLUSIVE,
            timezone,
        })
    }

    #[must_use]
    pub fn from_assumption(assumption: WakeupCostAssumption) -> Self {
        Self {
            average_wakeup_cost: assumption.as_percent(),
            ..Self::default()
        }
    }

    /// Returns a copy with a validated average cost per wake-up.
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `cost` is zero.
    pub const fn with_average_wakeup_cost(mut self, cost: Percent) -> Result<Self, BudgetError> {
        if cost.as_micro_percent() == 0 {
            return Err(BudgetError::InvalidConfig {
                reason: "average_wakeup_cost must be strictly positive (>= 0.000001%)",
            });
        }
        self.average_wakeup_cost = cost;
        Ok(self)
    }

    /// Returns a copy with a validated average cost per wake-up given as a percentage.
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `percent` is non-finite, out of range, or rounds
    /// to `0` micro-percents.
    pub fn with_average_wakeup_cost_percent(self, percent: f64) -> Result<Self, BudgetError> {
        let cost = Percent::from_f64(percent)?;
        self.with_average_wakeup_cost(cost)
    }

    #[must_use]
    pub const fn with_wakeup_cost_assumption(mut self, assumption: WakeupCostAssumption) -> Self {
        self.average_wakeup_cost = assumption.as_percent();
        self
    }

    /// Returns a copy with a validated weekly cost for the 08:00 health reports.
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if validation fails.
    pub const fn with_weekly_morning_reports_cost(
        mut self,
        cost: Percent,
    ) -> Result<Self, BudgetError> {
        self.weekly_morning_reports_cost = cost;
        Ok(self)
    }

    /// Returns a copy with a validated weekly cost for the 08:00 health reports given as a
    /// percentage.
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `percent` is non-finite or outside `0.0..=100.0`.
    pub fn with_weekly_morning_reports_cost_percent(
        self,
        percent: f64,
    ) -> Result<Self, BudgetError> {
        let cost = Percent::from_f64(percent)?;
        self.with_weekly_morning_reports_cost(cost)
    }

    /// Sets the weekly 08:00 reports cost from a single daily report cost multiplied by
    /// `working_days_per_week`.
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `daily_percent` is invalid or the weekly total
    /// exceeds `100.0%`.
    pub fn with_daily_morning_report_cost_percent(
        self,
        daily_percent: f64,
    ) -> Result<Self, BudgetError> {
        let daily = Percent::from_f64(daily_percent)?;
        let days_u32 =
            u32::try_from(self.working_days_per_week).map_err(|_| BudgetError::InvalidConfig {
                reason: "working_days_per_week out of u32 range",
            })?;
        let weekly_micros =
            daily
                .as_micro_percent()
                .checked_mul(days_u32)
                .ok_or(BudgetError::InvalidConfig {
                    reason: "weekly morning reports cost overflow",
                })?;
        let weekly = Percent::from_micro_percent(weekly_micros)?;
        self.with_weekly_morning_reports_cost(weekly)
    }

    /// Returns a copy with a validated number of working days per week (`1..=5`).
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `working_days_per_week` is outside `1..=5`.
    pub const fn with_working_days_per_week(
        mut self,
        working_days_per_week: usize,
    ) -> Result<Self, BudgetError> {
        if working_days_per_week == 0 || working_days_per_week > MAX_WORKING_DAYS_PER_WEEK {
            return Err(BudgetError::InvalidConfig {
                reason: "working_days_per_week must be within 1..=5",
            });
        }
        self.working_days_per_week = working_days_per_week;
        Ok(self)
    }

    /// Returns a copy with a validated exclusive upper bound on total Grok Bot usage
    /// (`0.0 < max_percent_exclusive <= 85.0`).
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `max_percent_exclusive` is non-finite, `<= 0.0`,
    /// or `> 85.0`.
    pub const fn with_max_grok_bot_usage_percent(
        mut self,
        max_percent_exclusive: f64,
    ) -> Result<Self, BudgetError> {
        if !max_percent_exclusive.is_finite()
            || max_percent_exclusive <= 0.0
            || max_percent_exclusive > MAX_GROK_BOT_USAGE_PERCENT_EXCLUSIVE
        {
            return Err(BudgetError::InvalidConfig {
                reason: "max_grok_bot_usage_percent must be finite and within (0.0, 85.0]",
            });
        }
        self.max_grok_bot_usage_percent = max_percent_exclusive;
        Ok(self)
    }

    #[must_use]
    pub const fn with_timezone(mut self, timezone: WindowTimezone) -> Self {
        self.timezone = timezone;
        self
    }

    #[must_use]
    pub fn compute_caps(&self) -> BudgetCaps {
        let limit_micros = u64::from(self.weekly_budget_limit.as_micro_percent());
        let reports_micros = u64::from(self.weekly_morning_reports_cost.as_micro_percent());
        let wakeup_micros = u64::from(self.average_wakeup_cost.as_micro_percent());

        let weekly_cap = if reports_micros >= limit_micros || wakeup_micros == 0 {
            0
        } else {
            let remaining_micros = limit_micros - reports_micros;
            let raw_cap = (remaining_micros - 1).div_euclid(wakeup_micros);
            usize::try_from(raw_cap).unwrap_or(usize::MAX)
        };

        let daily_cap = if weekly_cap == 0 {
            0
        } else {
            weekly_cap.div_ceil(self.working_days_per_week)
        };

        let projected_weekly_max_percent = self.projected_weekly_percent_for(weekly_cap);

        BudgetCaps {
            weekly_cap,
            daily_cap,
            working_days_per_week: self.working_days_per_week,
            weekly_budget_limit_percent: self.weekly_budget_limit.as_f64(),
            weekly_morning_reports_cost_percent: self.weekly_morning_reports_cost.as_f64(),
            average_wakeup_cost_percent: self.average_wakeup_cost.as_f64(),
            projected_weekly_max_percent,
        }
    }

    #[must_use]
    pub(crate) fn projected_weekly_percent_for(&self, wakeups: usize) -> f64 {
        let reports_micros = u64::from(self.weekly_morning_reports_cost.as_micro_percent());
        let wakeup_micros = u64::from(self.average_wakeup_cost.as_micro_percent());
        let count_u64 = u64::try_from(wakeups).unwrap_or(u64::MAX);
        let total_micros = reports_micros.saturating_add(count_u64.saturating_mul(wakeup_micros));
        micro_percent_u64_to_f64(total_micros)
    }

    #[must_use]
    pub const fn weekly_budget_limit(&self) -> Percent {
        self.weekly_budget_limit
    }

    #[must_use]
    pub const fn weekly_morning_reports_cost(&self) -> Percent {
        self.weekly_morning_reports_cost
    }

    #[must_use]
    pub const fn average_wakeup_cost(&self) -> Percent {
        self.average_wakeup_cost
    }

    #[must_use]
    pub const fn working_days_per_week(&self) -> usize {
        self.working_days_per_week
    }

    #[must_use]
    pub const fn max_grok_bot_usage_percent(&self) -> f64 {
        self.max_grok_bot_usage_percent
    }

    #[must_use]
    pub const fn timezone(&self) -> WindowTimezone {
        self.timezone
    }
}

fn micro_percent_u64_to_f64(micros: u64) -> f64 {
    if let Ok(micros_u32) = u32::try_from(micros) {
        return f64::from(micros_u32) / f64::from(MICRO_PERCENT_SCALE);
    }
    let scale = u64::from(MICRO_PERCENT_SCALE);
    let whole = micros.div_euclid(scale);
    let frac = micros.rem_euclid(scale);
    let whole_f64 = u32::try_from(whole).map_or_else(|_| f64::from(u32::MAX), f64::from);
    let frac_f64 = u32::try_from(frac).map_or(0.0, f64::from) / f64::from(MICRO_PERCENT_SCALE);
    whole_f64 + frac_f64
}
