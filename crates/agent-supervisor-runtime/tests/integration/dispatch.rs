#[path = "dispatch_support/mod.rs"]
mod dispatch_support;

use std::fs;

use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RouteDecision, RunnerError,
};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, WakeupDispatcher, WakeupOutcome, dispatch::FailureClass,
    dispatch::WorkflowDispatcher, dispatch::classify_failure,
};
use agent_supervisor_store::store::DecisionStatus;
use dispatch_support::{Commands, Harness, REPO, TestResult, WORK, now};

struct Quota;
impl CodexbarRunner for Quota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("fixture unavailable".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../tests/fixtures/codexbar/codex_usage_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }
    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../tests/fixtures/codexbar/codex_guard_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }
}
fn quota_route() -> RouteDecision {
    agent_supervisor_process::route::route_with_runner(&Quota)
}

#[test]
fn reuses_existing_session_and_sends_rendered_markdown_prompt() -> TestResult {
    let mut h = Harness::new(false)?;
    let config = h.root.join("config.toml");
    let workflow = fs::read_to_string(&config)?
        .replace(
            "priority = 60",
            "priority = 60\nwhen = [\"assigned\", \"structured\", \"open\"]",
        )
        .replace("\"ticket.description\"", "\"ticket.acceptance\"")
        .replace(
            "next = {pr_opened",
            "required_variables = [\"ticket.acceptance\"]\nnext = {pr_opened",
        );
    fs::write(config, workflow)?;
    fs::write(
        h.root.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}. {{ticket.acceptance}}",
    )?;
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
    let calls = dispatcher.commands.calls.borrow();
    assert!(
        !calls
            .iter()
            .any(|(_, args)| args.starts_with(&["worktree".to_owned(), "create".to_owned()]))
    );
    assert!(
        !calls
            .iter()
            .any(|(_, args)| args.starts_with(&["agent".to_owned(), "start".to_owned()]))
    );
    let prompt = calls
        .iter()
        .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
        .and_then(|(_, args)| args.get(3))
        .ok_or("prompt")?;
    let expected = format!(
        "Implement \n```text\n{WORK}\n```\n in \n```text\n{REPO}\n```\n. \n```text\nNeutral task body\n```\n"
    );
    assert_eq!(prompt, &expected);
    assert!(!prompt.contains("{{"));
    assert!(
        h.state
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|run| run.verified)
    );
    Ok(())
}

#[test]
fn creates_a_worktree_and_starts_each_supported_agent_only_after_searching() -> TestResult {
    for (agent, expected) in [
        (agent_supervisor_process::route::Agent::Codex, "codex"),
        (agent_supervisor_process::route::Agent::Agy, "agy"),
        (agent_supervisor_process::route::Agent::Grok, "cursor"),
    ] {
        let mut h = Harness::new(false)?;
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        dispatcher.commands.exists.set(false);
        dispatcher.commands.has_agent.set(false);
        h.batch.route.agent = agent;
        let mut quota = h
            .batch
            .route
            .evaluations
            .first()
            .ok_or("evaluation")?
            .clone();
        quota.agent = agent;
        quota.windows = vec![agent_supervisor_process::route::WindowUsage {
            name: "weekly".to_owned(),
            used_percent: 10.0,
        }];
        h.batch.route.evaluations.push(quota);
        let lock = h.lock()?;
        assert_eq!(
            dispatcher
                .dispatch_planned(
                    &lock,
                    &mut h.state,
                    &h.batch,
                    &[h.candidate.clone()],
                    &h.policy
                )?
                .0,
            WakeupOutcome::Sent
        );
        let calls = dispatcher.commands.calls.borrow();
        let creation = calls
            .iter()
            .position(|(_, args)| args.get(1).is_some_and(|arg| arg == "create"))
            .ok_or("creation")?;
        assert!(
            calls
                .iter()
                .take(creation)
                .any(|(_, args)| args == &["api", "snapshot"])
        );
        let start = calls
            .iter()
            .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
            .ok_or("start")?;
        assert!(start.1.windows(2).any(|args| args == ["--kind", expected]));
        assert_eq!(start.1.len(), 9);
        assert!(
            start
                .1
                .ends_with(&["--timeout".to_owned(), "10000".to_owned()])
        );
        assert!(
            calls
                .iter()
                .any(|(_, args)| args.iter().any(|arg| arg == "--no-focus"))
        );
    }
    Ok(())
}

#[test]
fn unknown_or_exhausted_quota_and_observe_policy_have_no_external_effects() -> TestResult {
    for mode in ["unknown", "85", "observe", "missing_guard", "guard85"] {
        let mut h = Harness::new(false)?;
        if mode == "observe" {
            for rule in h.policy.repositories.values_mut() {
                rule.policy = agent_supervisor_planning::RepositoryPolicy::Observe;
            }
        } else if matches!(mode, "unknown" | "85") {
            for evaluation in &mut h.batch.route.evaluations {
                if mode == "unknown" {
                    evaluation.windows.clear();
                } else {
                    for window in &mut evaluation.windows {
                        window.used_percent = 85.0;
                    }
                }
            }
        }
        if mode == "missing_guard" {
            for evaluation in &mut h.batch.route.evaluations {
                evaluation.guard = None;
            }
        }
        if mode == "guard85" {
            for evaluation in &mut h.batch.route.evaluations {
                if let Some(guard) = &mut evaluation.guard {
                    for check in &mut guard.checks {
                        check.remaining_percent = Some(15.0);
                    }
                }
            }
        }
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        let lock = h.lock()?;
        assert_eq!(
            dispatcher
                .dispatch_planned(
                    &lock,
                    &mut h.state,
                    &h.batch,
                    &[h.candidate.clone()],
                    &h.policy
                )?
                .0,
            WakeupOutcome::Skipped
        );
        assert!(dispatcher.commands.calls.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn a_sent_prompt_does_not_confirm_a_start_and_restart_never_replays_it() -> TestResult {
    let mut h = Harness::new(false)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.start_effective.set(false);
    let lock = h.lock()?;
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
    let mut recovered = lock.load_state()?.ok_or("state")?;
    assert!(
        !recovered
            .planning()
            .executions
            .get(WORK)
            .ok_or("execution")?
            .verified
    );
    dispatcher.recover(&lock, &mut recovered, &now()?)?;
    assert!(
        recovered
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "dispatch_start_unverified")
    );
    assert!(
        recovered
            .planning()
            .reservations
            .values()
            .all(|reservation| reservation.delivery
                == agent_supervisor_store::planning::ReservationDelivery::Starting)
    );
    dispatcher.commands.seq.set(2);
    *dispatcher.commands.status.borrow_mut() = "working".to_owned();
    dispatcher.recover(&lock, &mut recovered, &now()?)?;
    assert!(
        recovered
            .planning()
            .executions
            .get(WORK)
            .ok_or("execution")?
            .verified
    );
    assert!(
        recovered
            .decisions()
            .iter()
            .any(|decision| decision.id().as_str() == "launch-1"
                && decision.status() == DecisionStatus::Sent)
    );
    assert!(
        !recovered
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "dispatch_start_unverified")
    );
    let retired_alert = recovered
        .history()
        .iter()
        .find(|decision| decision.kind().as_str() == "dispatch_start_unverified")
        .ok_or("retired start alert")?;
    assert_eq!(retired_alert.status(), DecisionStatus::Obsolete);
    assert_eq!(
        retired_alert
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .map(agent_supervisor_domain::NonEmptyText::as_str),
        Some("Agent start verified")
    );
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
    Ok(())
}

#[test]
fn timeout_after_effective_submission_recovers_without_a_duplicate_launch() -> TestResult {
    let mut h = Harness::new(false)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.disconnect.set(true);
    let lock = h.lock()?;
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
    let mut recovered = lock.load_state()?.ok_or("state")?;
    dispatcher.recover(&lock, &mut recovered, &now()?)?;
    assert!(
        recovered
            .planning()
            .executions
            .get(WORK)
            .ok_or("execution")?
            .verified
    );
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
    Ok(())
}

#[test]
fn finish_without_expected_pr_is_reported_once_and_green_wait_is_silent() -> TestResult {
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
    dispatcher.commands.completion.set(Some(1));
    *dispatcher.commands.status.borrow_mut() = "done".to_owned();
    dispatcher.recover(&lock, &mut h.state, &now()?)?;
    assert_eq!(
        h.state
            .decisions()
            .iter()
            .filter(|decision| decision.kind().as_str() == "finished_without_pr")
            .count(),
        0
    );
    let confirmed_at = agent_supervisor_domain::Timestamp::parse("2026-12-15T14:05:00Z")?;
    let repeated_at = agent_supervisor_domain::Timestamp::parse("2026-12-15T14:07:00Z")?;
    dispatcher.recover(&lock, &mut h.state, &confirmed_at)?;
    dispatcher.recover(&lock, &mut h.state, &repeated_at)?;
    assert_eq!(
        h.state
            .decisions()
            .iter()
            .filter(|decision| decision.kind().as_str() == "finished_without_pr")
            .count(),
        1
    );
    let mut h = Harness::new(true)?;
    let body = fs::read_to_string(h.root.join("config.toml"))?
        .replace("[\"ci_passed\"]", "[\"ci_failed\"]")
        .replace(
            "\"ticket_ready\", \"ci_failed\", \"resume\"",
            "\"ticket_ready\", \"resume\"",
        );
    fs::write(h.root.join("config.toml"), body)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    assert_eq!(
        dispatcher
            .dispatch_planned(
                &lock,
                &mut h.state,
                &h.batch,
                &[h.candidate.clone()],
                &h.policy
            )?
            .0,
        WakeupOutcome::Skipped
    );
    assert!(dispatcher.commands.calls.borrow().is_empty());
    Ok(())
}

#[path = "dispatch_support/ci_tests.rs"]
mod ci_tests;

#[path = "dispatch_support/run_tests.rs"]
mod run_tests;

#[path = "dispatch_support/session_tests.rs"]
mod session_tests;

#[path = "dispatch_support/reservation_tests.rs"]
mod reservation_tests;

#[path = "dispatch_support/budget_tests.rs"]
mod budget_tests;

#[path = "dispatch_support/fallback_tests.rs"]
mod fallback_tests;

#[path = "dispatch_support/completion_tests.rs"]
mod completion_tests;
#[path = "dispatch_support/replay_tests.rs"]
mod replay_tests;

fn configure_profile(harness: &mut Harness, model: &str, pool: &str) -> TestResult {
    let path = harness.root.join("config.toml");
    let original = fs::read_to_string(&path)?;
    let settings = harness.root.join("claude.json");
    fs::write(
        &settings,
        r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"fixture-secret"}}"#,
    )?;
    let body = original
        .split("\n[profiles.worker]")
        .next()
        .ok_or("workflow")?
        .replace("profile = \"worker\"\n", "")
        .replace(
            "[workflows.ticket.steps.start]",
            "[workflows.ticket.steps.start]\nprofile = \"worker\"",
        );
    fs::write(
        path,
        format!(
            "{body}\n[profiles.worker]\nharness = \"claude\"\nmodel = {model:?}\nprovider_pool = {pool:?}\nsettings = {:?}\n",
            settings.to_string_lossy()
        ),
    )?;
    harness.config()?.configure_policy(&mut harness.policy)?;
    Ok(())
}

#[test]
fn named_models_use_the_same_measured_pool_and_preserve_launch_arguments() -> TestResult {
    for model in ["qwen3-coder", "gpt-oss-120b"] {
        let mut h = Harness::new(false)?;
        configure_profile(&mut h, model, "codex")?;
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        dispatcher.commands.has_agent.set(false);
        let lock = h.lock()?;
        assert_eq!(
            dispatcher
                .dispatch_planned(
                    &lock,
                    &mut h.state,
                    &h.batch,
                    &[h.candidate.clone()],
                    &h.policy
                )?
                .0,
            WakeupOutcome::Sent
        );
        let calls = dispatcher.commands.calls.borrow();
        let start = calls
            .iter()
            .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
            .ok_or("start")?;
        assert!(start.1.windows(2).any(|args| args == ["--kind", "claude"]));
        assert!(
            start.1.ends_with(&[
                "--".into(),
                "--model".into(),
                model.into(),
                "--settings".into(),
                h.root
                    .join("claude.json")
                    .canonicalize()?
                    .to_string_lossy()
                    .into_owned()
            ])
        );
        let persisted = lock.load_state()?.ok_or("state")?;
        let profile = persisted
            .planning()
            .executions
            .get(WORK)
            .and_then(|execution| execution.profile.as_ref())
            .ok_or("persisted profile")?;
        assert_eq!(profile.definition.model.as_deref(), Some(model));
        assert_eq!(profile.definition.provider_pool, "codex");
        assert!(!serde_json::to_string(&persisted)?.contains("fixture-secret"));
        let mut malformed = serde_json::to_value(&persisted)?;
        let definition = malformed
            .pointer_mut("/planning/executions/acme-corp~1service#1/profile/definition/model")
            .ok_or("persisted model")?;
        *definition = serde_json::json!("--dangerously-skip-permissions");
        assert!(
            serde_json::from_value::<agent_supervisor_store::store::MachineState>(malformed)
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn unknown_profile_pool_and_observe_policy_refuse_launch_despite_legacy_quota() -> TestResult {
    for (pool, observe) in [("local", false), ("codex", true)] {
        let mut h = Harness::new(false)?;
        configure_profile(&mut h, "qwen3-coder", pool)?;
        if observe {
            for rule in h.policy.repositories.values_mut() {
                rule.policy = agent_supervisor_planning::RepositoryPolicy::Observe;
            }
        }
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        let lock = h.lock()?;
        assert_eq!(
            dispatcher
                .dispatch_planned(
                    &lock,
                    &mut h.state,
                    &h.batch,
                    &[h.candidate.clone()],
                    &h.policy
                )?
                .0,
            WakeupOutcome::Skipped
        );
        assert!(dispatcher.commands.calls.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn incompatible_profile_changes_require_review_before_reusing_a_session() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_profile(&mut h, "qwen3-coder", "codex")?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.has_agent.set(false);
    let lock = h.lock()?;
    assert_eq!(
        dispatcher
            .dispatch_planned(
                &lock,
                &mut h.state,
                &h.batch,
                &[h.candidate.clone()],
                &h.policy
            )?
            .0,
        WakeupOutcome::Sent
    );
    dispatcher.commands.status.replace("idle".into());
    h.candidate.kind = agent_supervisor_planning::CandidateKind::Resume;
    lock.save_state(&h.state)?;
    h.state = lock.load_state()?.ok_or("persisted execution")?;
    dispatcher.commands.calls.borrow_mut().clear();
    assert_eq!(
        dispatcher
            .dispatch_planned(
                &lock,
                &mut h.state,
                &h.batch,
                &[h.candidate.clone()],
                &h.policy
            )?
            .0,
        WakeupOutcome::Sent
    );
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .all(|(_, args)| args.get(1).is_none_or(|arg| arg != "start"))
    );
    dispatcher.commands.status.replace("idle".into());
    configure_profile(&mut h, "gpt-oss-120b", "codex")?;
    dispatcher.commands.calls.borrow_mut().clear();
    let error = dispatcher
        .dispatch_planned(
            &lock,
            &mut h.state,
            &h.batch,
            &[h.candidate.clone()],
            &h.policy,
        )
        .err()
        .ok_or("incompatible resume accepted")?;
    assert!(error.to_string().contains("human review required"));
    assert!(dispatcher.commands.calls.borrow().iter().all(|(_, args)| {
        args.get(1)
            .is_none_or(|arg| arg != "prompt" && arg != "start")
    }));
    let profile = h
        .state
        .planning()
        .executions
        .get(WORK)
        .and_then(|execution| execution.profile.as_ref())
        .ok_or("original profile")?;
    assert_eq!(profile.definition.model.as_deref(), Some("qwen3-coder"));
    Ok(())
}

#[test]
fn interrupted_profile_start_cannot_fall_back_to_an_unverified_session() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow_path = h.root.join("config.toml");
    let legacy_workflow = fs::read_to_string(&workflow_path)?;
    configure_profile(&mut h, "qwen3-coder", "codex")?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.has_agent.set(false);
    dispatcher.commands.blocked_start.set(true);
    let lock = h.lock()?;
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
    h.state = lock.load_state()?.ok_or("profile history")?;
    assert!(h.state.planning().executions.is_empty());
    assert!(h.state.planning().profiled_work.contains(WORK));
    fs::write(workflow_path, legacy_workflow)?;
    h.config()?.configure_policy(&mut h.policy)?;
    dispatcher.commands.blocked_start.set(false);
    dispatcher.commands.status.replace("idle".into());
    dispatcher.commands.agent.replace("codex".into());
    dispatcher.commands.calls.borrow_mut().clear();
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;
    assert_eq!(outcome, WakeupOutcome::Skipped);
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .all(|(_, args)| args.get(1).is_none_or(|arg| arg != "prompt"))
    );
    let persisted = lock.load_state()?.ok_or("parked state")?;
    let decision = persisted
        .decisions()
        .iter()
        .find(|decision| decision.id().as_str() == h.candidate.id)
        .ok_or("parked decision")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    assert!(
        decision
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .is_some_and(|reason| reason.as_str().contains("human review required"))
    );
    Ok(())
}
