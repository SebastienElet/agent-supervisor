use super::*;
use crate::run::{BlockedConfig, BlockedScope};
use agent_supervisor_planning::{
    budget::{BudgetBlockReason, BudgetPolicy},
    wakeup::WakeupPolicy,
};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    herdr::parse_snapshot_str,
    route::{GuardWindow, Provider},
};
use agent_supervisor_store::store::{DecisionId, DecisionKind, StatePaths};
use std::error::Error;

struct Quota(Option<f64>);

impl CodexbarRunner for Quota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        let percent = self
            .0
            .filter(|_| provider == Provider::Cursor)
            .ok_or_else(|| RunnerError::SpawnFailed("usage unavailable".to_owned()))?;
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: serde_json::json!([{"provider":"cursor","usage":{"extraRateWindows":[
                {"id":"cursor-grok-bot","window":{"usedPercent":percent}}
            ]}}])
            .to_string(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Err(RunnerError::SpawnFailed("guard unavailable".to_owned()))
    }
}

#[test]
fn webhook_budget_deferral_does_not_close_the_local_delivery_gate() -> Result<(), Box<dyn Error>> {
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let state = MachineState::empty(RunMode::Live, now.clone());
    let pending = [DecisionRecord::new_pending(
        DecisionId::parse("pending-comment")?,
        DecisionKind::parse("pr_comment")?,
        vec!["github:example/project#1:comment=1".parse()?],
        agent_supervisor_domain::NonEmptyText::parse("New comment")?,
        now.clone(),
    )?];
    let budget = BudgetPolicy::default().with_max_grok_bot_usage_percent(85.0)?;
    let wakeup = WakeupPolicy::default();
    let planning = crate::plan::PlanPolicy::default();
    let paths = StatePaths::new(
        std::env::temp_dir().join(format!("local-budget-gate-{}", std::process::id())),
        RunMode::Live,
    );
    let inputs = PassInputs {
        mode: RunMode::Live,
        now: now.clone(),
        state_path: paths.state_file().display().to_string(),
        herdr_snapshot: parse_snapshot_str(include_str!(
            "../../../../../tests/fixtures/herdr/snapshot_no_agents.json"
        ))?,
        active_worktrees: Vec::new(),
        adapter_results: Vec::new(),
        degraded: BTreeMap::new(),
        route_decision: RouteDecision {
            agent: Agent::Codex,
            provider: Some(Provider::Codex),
            command: Some(vec!["codex".to_owned()]),
            evaluations: Vec::new(),
        },
        blocked_config: BlockedConfig::default(),
        blocked_scope: BlockedScope::default(),
    };
    for (usage, reason) in [
        (Some(85.0), BudgetBlockReason::GrokBotUsageExceeded),
        (None, BudgetBlockReason::GrokBotUsageUnknown),
    ] {
        let deferral = webhook_budget_deferral(&state, &now, &Quota(usage), Some(&budget))?
            .ok_or("webhook deferral")?;
        assert_eq!(deferral.reason, reason);
        assert!(
            delivery_gate(
                &state,
                &inputs,
                &pending,
                &paths,
                RunPassOptions {
                    planning: &planning,
                    cleanup: None,
                    incidents: None,
                    self_update: None,
                    worktree_overlaps: None,
                    loop_detection: None,
                    outcome_metrics: None,
                    policy: &wakeup,
                    blocked_config: BlockedConfig::default(),
                    blocked_scope: None,
                    budget_policy: Some(&budget),
                    session_events:
                        agent_supervisor_store::session_events::SessionEventConfig::default(),
                },
            )?
            .is_none()
        );
    }
    Ok(())
}

#[test]
fn webhook_budget_allows_low_usage_absent_limit_and_disabled_policy() -> Result<(), Box<dyn Error>>
{
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let state = MachineState::empty(RunMode::Live, now.clone());
    let configured = BudgetPolicy::default().with_max_grok_bot_usage_percent(95.0)?;
    assert!(
        webhook_budget_deferral(&state, &now, &Quota(Some(94.9)), Some(&configured))?.is_none()
    );
    assert!(
        webhook_budget_deferral(
            &state,
            &now,
            &Quota(Some(94.7)),
            Some(&BudgetPolicy::default())
        )?
        .is_none()
    );
    assert!(
        webhook_budget_deferral(&state, &now, &Quota(None), Some(&BudgetPolicy::default()))?
            .is_none()
    );
    assert!(webhook_budget_deferral(&state, &now, &Quota(None), None)?.is_none());
    Ok(())
}
