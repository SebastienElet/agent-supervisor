use super::*;

use agent_supervisor::{
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    run::{AdapterSource, HerdrSource, RunError, RunPolicies, run_pass_with_planning},
    state::{AdapterId, AdapterResult, ApiConsumption, Timestamp},
};

pub struct Herdr;
impl HerdrSource for Herdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!("../fixtures/herdr/snapshot_no_agents.json"))
    }
}
pub struct Source(pub AdapterResult);
impl AdapterSource for Source {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }
    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

#[test]
fn full_pass_confirms_only_an_observed_start_and_retains_live_unverified_binding() -> TestResult {
    for effective in [false, true] {
        let h = Harness::new(false)?;
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        dispatcher.commands.start_effective.set(effective);
        let source = Source(h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone());
        let policies = RunPolicies {
            planning: h.policy.clone(),
            ..RunPolicies::default()
        };
        let run = |minute: u8| {
            run_pass_with_planning(
                &h.store,
                Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
                    .map_err(RunError::Validation)?,
                &dispatcher.commands,
                &[&source],
                &Quota,
                &dispatcher,
                &policies,
            )
        };
        run(0)?;
        let result = run(2);
        if effective {
            assert_eq!(result?.sent_decisions.len(), 1);
        } else {
            assert!(result.is_err());
        }
        let state = h.store.load_state()?.ok_or("state")?;
        let execution = state.planning().executions.get(WORK).ok_or("execution")?;
        assert_eq!(execution.verified, effective);
        assert!(execution.submitted);
        assert!(state.planning().reservations.is_empty());
        let repeated = run(14)?;
        assert!(repeated.sent_decisions.is_empty());
        assert_eq!(repeated.plan.ok_or("plan")?.capacity.active.used, 1);
        assert_eq!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn repository_overrides_are_reloaded_and_missing_required_values_refuse_before_launch() -> TestResult
{
    let mut h = Harness::new(false)?;
    fs::write(
        h.root.join("prompts/start.md"),
        "Updated scoped prompt {{ticket.description}}",
    )?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg.contains("Updated scoped prompt")))
    );
    let workflow = fs::read_to_string(h.root.join("workflows.toml"))?.replace(
        "variables = [",
        "required_variables = [\"pr.head\"]\nvariables = [",
    );
    fs::write(h.root.join("workflows.toml"), workflow)?;
    dispatcher.commands.calls.borrow_mut().clear();
    assert!(
        dispatcher
            .dispatch_planned(
                &lock,
                &mut h.state,
                &h.batch,
                &[h.candidate.clone()],
                &h.policy
            )
            .is_err()
    );
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, args)| program == "herdr" && args != &["api", "snapshot"])
    );
    Ok(())
}

#[test]
fn green_ci_with_a_human_review_step_is_retired_without_a_prompt_or_notification() -> TestResult {
    let mut h = Harness::new(true)?;
    let original = h.batch.decisions.first().ok_or("decision")?;
    let mut events = original.event_ids().to_vec();
    for event in &mut events {
        if let agent_supervisor::state::EventId::CiRun { conclusion, .. } = event {
            *conclusion = agent_supervisor::state::CiConclusion::Success;
        }
    }
    let green = agent_supervisor::store::DecisionRecord::new_pending(
        agent_supervisor::store::DecisionId::parse("green-ci")?,
        agent_supervisor::store::DecisionKind::parse("ci_passed")?,
        events,
        agent_supervisor::state::NonEmptyText::parse("All checks passed; human review expected")?,
        now()?,
    )?;
    let id = green.id().clone();
    h.state.insert_pending_decision(green)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    dispatcher.recover(&lock, &mut h.state, &now()?)?;
    assert_eq!(
        h.state.find_decision(&id).ok_or("green decision")?.status(),
        DecisionStatus::Obsolete
    );
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.get(1).is_some_and(|command| command == "prompt"))
    );
    Ok(())
}

#[test]
fn persisted_execution_rejects_an_invalid_submission_or_attempt_count() -> TestResult {
    let mut h = Harness::new(false)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;
    let mut value = serde_json::to_value(&h.state)?;
    *value
        .pointer_mut("/planning/executions/acme-corp~1service#1/submitted")
        .ok_or("execution")? = serde_json::json!(false);
    assert!(serde_json::from_value::<agent_supervisor::store::MachineState>(value).is_err());
    h.state
        .planning_mut()
        .ci_attempts
        .insert("github:acme-corp/service#7".to_owned(), 3);
    assert!(
        serde_json::from_value::<agent_supervisor::store::MachineState>(serde_json::to_value(
            &h.state
        )?)
        .is_err()
    );
    Ok(())
}

#[test]
fn resolved_step_priority_orders_the_common_queue_and_caps_are_tightened() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow = fs::read_to_string(h.root.join("workflows.toml"))?
        .replace("priority = 60", "priority = 999");
    fs::write(
        h.root.join("workflows.toml"),
        format!("{workflow}\n[global.caps]\nactive_agents = 1\n"),
    )?;
    h.config()?.configure_policy(&mut h.policy)?;
    assert_eq!(h.policy.caps.active_agents, 1);
    h.candidate.id = "z-service".to_owned();
    let mut other = h.candidate.clone();
    other.id = "a-web".to_owned();
    other.work_id = "acme-corp/web#2".to_owned();
    other.repository = Some(agent_supervisor::state::RepositoryId::parse(
        "acme-corp/web",
    )?);
    h.policy.repositories.insert(
        other.repository.clone().ok_or("repo")?,
        h.policy.repositories.values().next().ok_or("rule")?.clone(),
    );
    let snapshot = agent_supervisor::plan::PlanSnapshot {
        profile_routes: std::collections::BTreeMap::new(),
        candidates: vec![other, h.candidate.clone()],
        workload: vec![],
        quota_used_percent: Some(10.0),
    };
    let result = agent_supervisor::plan::plan(
        &snapshot,
        &h.policy,
        &agent_supervisor::plan::PlanState::default(),
        &now()?,
    )?;
    assert_eq!(
        result
            .selected()
            .next()
            .map(|candidate| candidate.id.as_str()),
        Some("z-service")
    );
    assert_eq!(
        result
            .selected()
            .next()
            .and_then(|candidate| candidate.step_score),
        Some(999)
    );
    Ok(())
}

#[test]
fn a_terminal_step_that_does_not_expect_a_pr_finishes_without_a_missing_pr_alert() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow = fs::read_to_string(h.root.join("workflows.toml"))?
        .replace("next = {pr_opened = \"wait\"}", "");
    fs::write(h.root.join("workflows.toml"), workflow)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;
    dispatcher.commands.completion.set(Some(1));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    dispatcher.recover(&lock, &mut h.state, &now()?)?;
    assert!(
        !h.state
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "finished_without_pr")
    );
    Ok(())
}

#[test]
fn a_ci_failure_follows_the_documented_pr_opened_wait_transition() -> TestResult {
    let mut h = Harness::new(true)?;
    let workflow = fs::read_to_string(h.root.join("workflows.toml"))?
        .replace(
            "on = [\"ticket_ready\", \"ci_failed\", \"resume\"]",
            "on = [\"ticket_ready\"]",
        )
        .replace(
            "action = \"wait\"",
            "action = \"wait\"\nnext = {ci_failed = \"start\"}",
        );
    let workflow = workflow.replace(
        "[workflows.ticket.steps.wait]",
        "[workflows.ticket.steps.wait]\nmax_visits = 3",
    );
    fs::write(h.root.join("workflows.toml"), workflow)?;
    h.state.planning_mut().executions.insert(
        WORK.to_owned(),
        agent_supervisor::run::dispatch::Execution {
            profile: None,
            decision_id: "launch-1".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term-1".to_owned(),
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
        },
    );
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    let result = dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;
    assert_eq!(result.0, WakeupOutcome::Sent);
    Ok(())
}

#[test]
fn several_failed_checks_on_one_pr_launch_exactly_one_step_per_pass() -> TestResult {
    struct ChangingSource(std::cell::RefCell<AdapterResult>);
    impl AdapterSource for ChangingSource {
        fn adapter_id(&self) -> AdapterId {
            AdapterId::Github
        }
        fn collect(
            &self,
            _previous: Option<&ApiConsumption>,
            _now: Timestamp,
        ) -> Result<AdapterResult, RunError> {
            Ok(self.0.borrow().clone())
        }
    }
    let h = Harness::new(true)?;
    let mut red = serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    *red.pointer_mut("/tickets/0/has_open_pull_request")
        .ok_or("ticket")? = serde_json::json!(true);
    let checks = red
        .pointer_mut("/pull_requests/0/ci_runs")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("checks")?;
    let mut other = checks.first().ok_or("check")?.clone();
    *other.get_mut("id").ok_or("id")? = serde_json::json!("11");
    *other.get_mut("name").ok_or("name")? = serde_json::json!("lint");
    checks.push(other);
    let mut initial = red.clone();
    for check in initial
        .pointer_mut("/pull_requests/0/ci_runs")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("checks")?
    {
        *check.get_mut("status").ok_or("status")? = serde_json::json!("in_progress");
        *check.get_mut("conclusion").ok_or("conclusion")? = serde_json::Value::Null;
    }
    let source = ChangingSource(std::cell::RefCell::new(serde_json::from_value(initial)?));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    run_pass_with_planning(
        &h.store,
        now()?,
        &Herdr,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    *source.0.borrow_mut() = serde_json::from_value(red)?;
    let result = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &Herdr,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(result.sent_decisions.len(), 1);
    assert_eq!(result.pending_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.get(1).is_some_and(|command| command == "prompt"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn rejected_agent_start_releases_capacity_and_a_later_pass_can_retry() -> TestResult {
    let h = Harness::new(false)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    dispatcher.commands.reject_start.set(true);
    let source = Source(h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone());
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let run = |minute: u8| {
        run_pass_with_planning(
            &h.store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
                .map_err(RunError::Validation)?,
            &dispatcher.commands,
            &[&source],
            &Quota,
            &dispatcher,
            &policies,
        )
    };
    run(0)?;
    assert!(
        matches!(run(2), Err(RunError::WakeupDispatch { message }) if message.contains("start rejected"))
    );
    let failed = h.store.load_state()?.ok_or("state")?;
    assert!(failed.planning().reservations.is_empty());
    assert!(failed.planning().executions.is_empty());
    assert!(failed.planning().wakeups.is_empty());
    assert!(!dispatcher.commands.exists.get());
    dispatcher.commands.reject_start.set(false);
    assert_eq!(run(3)?.sent_decisions.len(), 1);
    let retried = h.store.load_state()?.ok_or("state")?;
    assert!(retried.planning().reservations.is_empty());
    assert!(
        retried
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|e| e.verified)
    );
    Ok(())
}

#[test]
fn preview_resolves_the_selected_profile_and_checks_its_own_pool() -> TestResult {
    for (pool, expected) in [
        ("local", agent_supervisor::plan::Reason::QuotaUnknown),
        ("cursor", agent_supervisor::plan::Reason::Selected),
    ] {
        let mut h = Harness::new(false)?;
        super::configure_profile(&mut h, "qwen3-coder", pool)?;
        h.state.planning_mut().reservations.clear();
        let lock = h.lock()?;
        lock.save_state(&h.state)?;
        lock.release()?;
        let source = Source(h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone());
        let policies = RunPolicies {
            planning: h.policy.clone(),
            ..RunPolicies::default()
        };
        let report = agent_supervisor::run::preview_pass(
            &h.store,
            now()?,
            &Herdr,
            &[&source],
            &ProfileQuota,
            &policies,
        )?;
        assert!(report.preview);
        assert_eq!(
            report.route.as_ref().map(|route| route.agent),
            Some(agent_supervisor::route::Agent::Codex)
        );
        let plan = report.plan.ok_or("plan")?;
        let item = plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == WORK)
            .ok_or("candidate")?;
        assert_eq!(item.reason, expected);
        let profile = item.profile.as_ref().ok_or("resolved profile")?;
        assert_eq!(profile.definition.provider_pool, pool);
        assert_eq!(profile.origin, "global.workflow");
        assert_eq!(
            h.store
                .load_state()?
                .ok_or("state")?
                .planning()
                .executions
                .len(),
            0
        );
    }
    Ok(())
}

struct ProfileQuota;
impl CodexbarRunner for ProfileQuota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider == Provider::Cursor {
            return Ok(CommandOutput {
                exit_code: Some(0),
                stdout: include_str!("../fixtures/codexbar/cursor_usage_ok.json").to_owned(),
                stderr: String::new(),
            });
        }
        Quota.run_usage(provider)
    }
    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        if provider == Provider::Cursor {
            return Ok(CommandOutput {
                exit_code: Some(0),
                stdout: match window {
                    GuardWindow::Session => {
                        include_str!("../fixtures/codexbar/cursor_guard_session_ok.json")
                    }
                    GuardWindow::Weekly => {
                        include_str!("../fixtures/codexbar/cursor_guard_weekly_ok.json")
                    }
                }
                .to_owned(),
                stderr: String::new(),
            });
        }
        Quota.run_guard(provider, window)
    }
}
