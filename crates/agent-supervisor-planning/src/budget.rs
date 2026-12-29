mod error;
mod guard;
mod percent;
mod policy;

pub use agent_supervisor_domain::{GrokBotUsageProbe, GrokBotUsageReading};
pub use error::BudgetError;
pub use guard::{
    BudgetBlockReason, BudgetCounters, BudgetDeferral, BudgetGate, evaluate_budget_gate,
};
pub use percent::{
    MAX_PERCENT_MICROS, MICRO_PERCENT_SCALE, PLAN_WAKEUP_COST_HIGH_PERCENT,
    PLAN_WAKEUP_COST_LOW_PERCENT, PLAN_WAKEUP_COST_NOMINAL_PERCENT, Percent,
    WEEKLY_BUDGET_LIMIT_MICROS, WEEKLY_BUDGET_LIMIT_PERCENT, WakeupCostAssumption,
};
pub use policy::{
    BudgetCaps, BudgetPolicy, DEFAULT_DAILY_MORNING_REPORT_COST_PERCENT,
    DEFAULT_WEEKLY_MORNING_REPORTS_COST_PERCENT, DEFAULT_WORKING_DAYS_PER_WEEK,
};
