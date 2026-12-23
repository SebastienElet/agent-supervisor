use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::budget::{
    BudgetError, BudgetGate, BudgetPolicy, GrokBotUsageProbe, evaluate_budget_gate,
};
use agent_supervisor_process::{route::CodexbarRunner, usage::read_grok_bot_usage};
use agent_supervisor_store::store::{DecisionStatus, MachineState};

/// Evaluates the budget gate against persisted wake-up history in [`MachineState`] and live
/// `codexbar` `cursor-grok-bot` usage when a Grok Bot usage limit is configured.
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
    let probe = if policy.max_grok_bot_usage_percent().is_some() {
        read_grok_bot_usage(codexbar)
    } else {
        GrokBotUsageProbe::Unknown {
            reason: "Grok Bot usage limit is not configured".to_owned(),
        }
    };
    evaluate_budget_gate(now, &history, &probe, policy)
}
