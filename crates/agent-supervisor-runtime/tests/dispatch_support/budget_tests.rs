use super::*;

use agent_supervisor_domain::{AdapterId, Timestamp};
use agent_supervisor_planning::budget::BudgetBlockReason;
use agent_supervisor_runtime::run::{RunPolicies, WakeupBatch, run_pass_with_sources};
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};
use std::{cell::RefCell, rc::Rc};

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
            "../../../../tests/fixtures/codexbar/cursor_usage_ok.json"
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

struct Notifications(Rc<RefCell<Vec<WakeupBatch>>>);

impl WakeupDispatcher for Notifications {
    fn dispatch(
        &self,
        batch: &WakeupBatch,
    ) -> Result<WakeupOutcome, agent_supervisor_runtime::run::RunError> {
        self.0.borrow_mut().push(batch.clone());
        Ok(WakeupOutcome::Sent)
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
fn absent_grok_bot_limit_delivers_local_dispatch_and_notifications_on_high_or_unknown_usage()
-> TestResult {
    for usage in [Some(94.7), Some(100.0), None] {
        let h = Harness::new(false)?;
        let notifications = Rc::new(RefCell::new(Vec::new()));
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(Notifications(Rc::clone(&notifications))),
        };
        dispatcher.commands.exists.set(false);
        dispatcher.commands.has_agent.set(false);
        let source =
            run_tests::Source(h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone());
        let policies = RunPolicies {
            planning: h.policy.clone(),
            ..RunPolicies::default()
        };
        let run = |minute| {
            run_pass_with_sources(
                &h.store,
                Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
                    .map_err(agent_supervisor_runtime::run::RunError::Validation)?,
                &dispatcher.commands,
                &[&source],
                &GrokQuota(usage),
                &dispatcher,
                &policies,
            )
        };
        run(0)?;
        let notification_id = DecisionId::parse("human-notification")?;
        let lock = h.lock()?;
        let mut state = lock.load_state()?.ok_or("baseline")?;
        state.insert_pending_decision(DecisionRecord::new_pending(
            notification_id.clone(),
            DecisionKind::parse("workflow_human")?,
            h.batch
                .decisions
                .first()
                .ok_or("decision")?
                .event_ids()
                .to_vec(),
            agent_supervisor_domain::NonEmptyText::parse("Human input required")?,
            now()?,
        )?)?;
        lock.save_state(&state)?;
        lock.release()?;
        let report = run(2)?;
        assert!(report.budget_deferral.is_none(), "{report:?}");
        assert_eq!(report.sent_decisions, vec![notification_id]);
        assert_eq!(notifications.borrow().len(), 1);
        let launch_report = run(14)?;
        assert!(launch_report.budget_deferral.is_none(), "{launch_report:?}");
        assert_eq!(launch_report.sent_decisions.len(), 1);
        let state = h.store.load_state()?.ok_or("state")?;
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
    let h = Harness::new(false)?;
    let notifications = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(Notifications(Rc::clone(&notifications))),
    };
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    let source = run_tests::Source(h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone());
    let policies = RunPolicies {
        planning: h.policy.clone(),
        budget: agent_supervisor_planning::budget::BudgetPolicy::default()
            .with_max_grok_bot_usage_percent(limit)?,
        ..RunPolicies::default()
    };
    let run = |minute, usage| {
        run_pass_with_sources(
            &h.store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
                .map_err(agent_supervisor_runtime::run::RunError::Validation)?,
            &dispatcher.commands,
            &[&source],
            &GrokQuota(usage),
            &dispatcher,
            &policies,
        )
    };
    run(0, usage)?;
    let notification_id = DecisionId::parse("human-notification")?;
    if with_notification {
        let lock = h.lock()?;
        let mut state = lock.load_state()?.ok_or("baseline")?;
        state.insert_pending_decision(DecisionRecord::new_pending(
            notification_id.clone(),
            DecisionKind::parse("workflow_human")?,
            h.batch
                .decisions
                .first()
                .ok_or("decision")?
                .event_ids()
                .to_vec(),
            agent_supervisor_domain::NonEmptyText::parse("Human input required")?,
            now()?,
        )?)?;
        lock.save_state(&state)?;
        lock.release()?;
    }
    let report = run(2, usage)?;
    assert_eq!(report.sent_decisions.len(), 1, "{report:?}");
    assert_eq!(
        report.budget_deferral.as_ref().map(|value| value.reason),
        Some(reason)
    );
    assert!(notifications.borrow().is_empty());
    let state = h.store.load_state()?.ok_or("state")?;
    if with_notification {
        assert_eq!(
            state
                .find_decision(&notification_id)
                .ok_or("notification")?
                .status(),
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
    assert!(state.planning().reservations.is_empty());
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.windows(2).any(|words| words == ["--kind", "codex"]))
    );
    assert!(run(14, usage)?.sent_decisions.is_empty());
    if with_notification {
        let delivered = run(26, Some(42.0))?;
        assert!(delivered.budget_deferral.is_none());
        assert_eq!(delivered.sent_decisions, vec![notification_id]);
        assert_eq!(notifications.borrow().len(), 1);
    }
    Ok(())
}

#[test]
fn dispatch_config_configure_policies_applies_optional_toml_budget_limit() -> TestResult {
    let mut h = Harness::new(false)?;
    let mut budget = agent_supervisor_planning::budget::BudgetPolicy::default();
    h.config()?.configure_policies(&mut h.policy, &mut budget)?;
    assert_eq!(budget.max_grok_bot_usage_percent(), None);

    let workflows_path = h.root.join("workflows.toml");
    let body = std::fs::read_to_string(&workflows_path)?;
    std::fs::write(
        &workflows_path,
        format!("{body}\n[global.budget]\nmax_grok_bot_usage_percent = 95.5\n"),
    )?;
    h.config()?.configure_policies(&mut h.policy, &mut budget)?;
    assert_eq!(budget.max_grok_bot_usage_percent(), Some(95.5));
    Ok(())
}
