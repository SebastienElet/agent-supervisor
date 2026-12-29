use std::fmt;

use serde::{Deserialize, Serialize};

use super::BudgetError;

pub(super) const MICRO_PERCENT_SCALE: u32 = 1_000_000;
const MAX_PERCENT_MICROS: u32 = 100 * MICRO_PERCENT_SCALE;
pub(super) const WEEKLY_BUDGET_LIMIT_MICROS: u32 = 2 * MICRO_PERCENT_SCALE;
pub const WEEKLY_BUDGET_LIMIT_PERCENT: f64 = 2.0;
pub const PLAN_WAKEUP_COST_LOW_PERCENT: f64 = 0.04;
pub const PLAN_WAKEUP_COST_NOMINAL_PERCENT: f64 = 0.06;
pub const PLAN_WAKEUP_COST_HIGH_PERCENT: f64 = 0.09;

const LOW_ASSUMPTION_MICROS: u32 = 40_000;
const NOMINAL_ASSUMPTION_MICROS: u32 = 60_000;
const HIGH_ASSUMPTION_MICROS: u32 = 90_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Percent(u32);

impl Percent {
    /// Parses a finite percentage in `0.0..=100.0` at micro-percent (`1e-6%`) resolution.
    ///
    /// # Errors
    /// Returns [`BudgetError::InvalidConfig`] if `value` is non-finite or outside `0.0..=100.0`.
    pub(super) fn from_f64(value: f64) -> Result<Self, BudgetError> {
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

    pub(super) const fn from_valid_micros(micro_percent: u32) -> Self {
        Self(micro_percent)
    }

    #[must_use]
    pub(super) const fn as_micro_percent(self) -> u32 {
        self.0
    }

    #[must_use]
    pub(super) fn as_f64(self) -> f64 {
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
    pub(super) const fn as_percent(self) -> Percent {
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

pub(super) fn micro_percent_u64_to_f64(micros: u64) -> f64 {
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
