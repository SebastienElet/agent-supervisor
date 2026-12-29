use std::{cell::RefCell, rc::Rc};

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_planning::budget::{BudgetBlockReason, BudgetPolicy};
use agent_supervisor_runtime::run::{RunError, RunPolicies, RunReport, run_pass_with_sources};
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};

use super::{
    dispatch_support::harness::{SpyNotifications, StaticAdapter},
    *,
};

struct GrokQuota(Option<f64>);

impl CodexbarRunner for GrokQuota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Cursor {
            return Quota.run_usage(provider);
        }
        let percent = self
            .0
            .ok_or_else(|| RunnerError::SpawnFailed("usage unavailable".into()))?;
        let mut usage: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../tests/fixtures/codexbar/cursor_usage_ok.json"
        ))
        .map_err(|error| RunnerError::SpawnFailed(error.to_string()))?;
        let windows = usage
            .pointer_mut("/0/usage/extraRateWindows")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| RunnerError::SpawnFailed("missing windows".into()))?;
        for window in windows {
            if window.get("id").and_then(serde_json::Value::as_str) == Some("cursor-grok-bot") {
                *window
                    .pointer_mut("/window/usedPercent")
                    .ok_or_else(|| RunnerError::SpawnFailed("missing usage percentage".into()))? =
                    serde_json::json!(percent);
            }
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: usage.to_string(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Quota.run_guard(provider, window)
    }
}

struct BudgetFixture {
    h: Harness,
    source: StaticAdapter,
    notifications: Rc<RefCell<Vec<String>>>,
    dispatcher: WorkflowDispatcher<Commands>,
    policies: RunPolicies,
}

impl BudgetFixture {
    fn new(limit: Option<f64>) -> Result<Self, Box<dyn std::error::Error>> {
        let h = Harness::new(false)?;
        let notifications = Rc::new(RefCell::new(Vec::new()));
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(SpyNotifications(Rc::clone(&notifications))),
        };
        dispatcher.commands.exists.set(false);
        dispatcher.commands.has_agent.set(false);
        let source = h.github_source()?;
        let budget = match limit {
            Some(pct) => BudgetPolicy::default().with_max_grok_bot_usage_percent(pct)?,
            None => BudgetPolicy::default(),
        };
        let policies = RunPolicies {
            planning: h.policy.clone(),
            budget,
            ..RunPolicies::default()
        };
        Ok(Self {
            h,
            source,
            notifications,
            dispatcher,
            policies,
        })
    }

    fn run(&self, minute: u8, usage: Option<f64>) -> Result<RunReport, RunError> {
        run_pass_with_sources(
            &self.h.store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
                .map_err(RunError::Validation)?,
            &self.dispatcher.commands,
            &[&self.source],
            &GrokQuota(usage),
            &self.dispatcher,
            &self.policies,
        )
    }

    fn insert_human_notification(&self) -> Result<DecisionId, Box<dyn std::error::Error>> {
        let notification_id = DecisionId::parse("human-notification")?;
        let lock = self.h.lock()?;
        let mut state = lock.load_state()?.ok_or("baseline")?;
        state.insert_pending_decision(DecisionRecord::new_pending(
            notification_id.clone(),
            DecisionKind::parse("workflow_human")?,
            self.h
                .batch
                .decisions
                .first()
                .ok_or("decision")?
                .event_ids()
                .to_vec(),
            NonEmptyText::parse("Human input required")?,
            now()?,
        )?)?;
        lock.save_state(&state)?;
        lock.release()?;
        Ok(notification_id)
    }
}

#[test]
fn local_dispatch_succeeds_while_webhook_budget_defers_notifications() -> TestResult {
    for (limit, usage, reason) in [
        (85.0, Some(85.0), BudgetBlockReason::GrokBotUsageExceeded),
        (95.0, Some(95.0), BudgetBlockReason::GrokBotUsageExceeded),
        (95.0, Some(99.0), BudgetBlockReason::GrokBotUsageExceeded),
        (95.0, None, BudgetBlockReason::GrokBotUsageUnknown),
    ] {
        for with_notification in [false, true] {
            assert_local_dispatch(limit, usage, reason, with_notification)?;
        }
    }
    Ok(())
}

#[test]
fn absent_grok_bot_limit_allows_local_dispatch_without_workflow_wait_webhooks() -> TestResult {
    for usage in [Some(94.7), Some(100.0), None] {
        let f = BudgetFixture::new(None)?;
        f.run(0, usage)?;
        let notification_id = f.insert_human_notification()?;
        let report = f.run(2, usage)?;
        assert!(report.budget_deferral.is_none(), "{report:?}");
        assert_eq!(report.sent_decisions.len(), 1);
        assert!(f.notifications.borrow().is_empty());
        let next = f.run(14, usage)?;
        assert!(next.sent_decisions.is_empty());
        assert!(next.pending_decisions.contains(&notification_id));
        let state = f.h.store.load_state()?.ok_or("state")?;
        assert!(
            state
                .planning()
                .executions
                .get(WORK)
                .is_some_and(|run| run.verified)
        );
    }
    Ok(())
}

fn assert_local_dispatch(
    limit: f64,
    usage: Option<f64>,
    reason: BudgetBlockReason,
    with_notification: bool,
) -> TestResult {
    let f = BudgetFixture::new(Some(limit))?;
    f.run(0, usage)?;
    let notification_id = if with_notification {
        Some(f.insert_human_notification()?)
    } else {
        None
    };
    let report = f.run(2, usage)?;
    assert_eq!(report.sent_decisions.len(), 1, "{report:?}");
    assert_eq!(
        report.budget_deferral.as_ref().map(|value| value.reason),
        Some(reason)
    );
    assert!(f.notifications.borrow().is_empty());
    let state = f.h.store.load_state()?.ok_or("state")?;
    if let Some(id) = &notification_id {
        assert_eq!(
            state.find_decision(id).ok_or("notification")?.status(),
            DecisionStatus::Pending
        );
    }
    assert!(
        state
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|run| run.verified)
    );
    assert!(
        f.dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.windows(2).any(|words| words == ["--kind", "codex"]))
    );
    assert!(f.run(14, usage)?.sent_decisions.is_empty());
    if let Some(id) = &notification_id {
        let delivered = f.run(26, Some(42.0))?;
        assert!(delivered.budget_deferral.is_none());
        assert!(delivered.sent_decisions.is_empty());
        assert!(delivered.pending_decisions.contains(id));
        assert!(f.notifications.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn dispatch_config_configure_policies_applies_optional_toml_budget_limit() -> TestResult {
    let mut h = Harness::new(false)?;
    let mut budget = BudgetPolicy::default();
    h.config()?.configure_policies(&mut h.policy, &mut budget)?;
    assert_eq!(budget.max_grok_bot_usage_percent(), None);

    let config_path = h.root.join("config.toml");
    let body = fs::read_to_string(&config_path)?;
    fs::write(
        &config_path,
        format!("{body}\n[budget]\nmax_grok_bot_usage_percent = 95.5\n"),
    )?;
    h.config()?.configure_policies(&mut h.policy, &mut budget)?;
    assert_eq!(budget.max_grok_bot_usage_percent(), Some(95.5));
    Ok(())
}
