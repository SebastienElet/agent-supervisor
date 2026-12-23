use super::{BudgetError, BudgetGate, BudgetPolicy, evaluate_budget_gate, read_grok_bot_usage};
use crate::{
    route::CodexbarRunner,
    state::Timestamp,
    store::{DecisionStatus, MachineState},
};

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
