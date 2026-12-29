mod error;
mod guard;
mod percent;
mod policy;

pub use agent_supervisor_domain::{GrokBotUsageProbe, GrokBotUsageReading};
pub use error::BudgetError;
pub use guard::{
    BudgetBlockReason, BudgetCounters, BudgetDeferral, BudgetGate, evaluate_budget_gate,
};
use percent::WEEKLY_BUDGET_LIMIT_MICROS;
pub use percent::{
    PLAN_WAKEUP_COST_HIGH_PERCENT, PLAN_WAKEUP_COST_LOW_PERCENT, PLAN_WAKEUP_COST_NOMINAL_PERCENT,
    Percent, WEEKLY_BUDGET_LIMIT_PERCENT, WakeupCostAssumption,
};
pub use policy::{BudgetCaps, BudgetPolicy, DEFAULT_WEEKLY_MORNING_REPORTS_COST_PERCENT};
