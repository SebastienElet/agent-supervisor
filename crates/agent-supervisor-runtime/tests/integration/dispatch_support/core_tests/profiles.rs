use std::fs;

use agent_supervisor_planning::{CandidateKind, RepositoryPolicy};
use agent_supervisor_runtime::run::WakeupOutcome;
use agent_supervisor_store::store::{DecisionStatus, MachineState};

use super::*;

#[test]
fn named_models_use_the_same_measured_pool_and_preserve_launch_arguments() -> TestResult {
    for model in ["qwen3-coder", "gpt-oss-120b"] {
        let mut h = Harness::new(false)?;
        configure_profile(&mut h, model, "codex")?;
        let dispatcher = h.dispatcher()?;
        dispatcher.commands.has_agent.set(false);
        let lock = h.lock()?;
        assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Sent);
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
        assert!(serde_json::from_value::<MachineState>(malformed).is_err());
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
                rule.policy = RepositoryPolicy::Observe;
            }
        }
        let dispatcher = h.dispatcher()?;
        let lock = h.lock()?;
        assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Skipped);
        assert!(dispatcher.commands.calls.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn incompatible_profile_changes_require_review_before_reusing_a_session() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_profile(&mut h, "qwen3-coder", "codex")?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    let lock = h.lock()?;
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Sent);
    dispatcher.commands.status.replace("idle".into());
    h.candidate.kind = CandidateKind::Resume;
    lock.save_state(&h.state)?;
    h.state = lock.load_state()?.ok_or("persisted execution")?;
    dispatcher.commands.calls.borrow_mut().clear();
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Sent);
    assert_eq!(dispatcher.commands.start_count(), 0);
    dispatcher.commands.status.replace("idle".into());
    configure_profile(&mut h, "gpt-oss-120b", "codex")?;
    dispatcher.commands.calls.borrow_mut().clear();
    let error = h
        .dispatch_once(&lock, &dispatcher)
        .err()
        .ok_or("incompatible resume accepted")?;
    assert!(error.to_string().contains("human review required"));
    assert_eq!(dispatcher.commands.prompt_count(), 0);
    assert_eq!(dispatcher.commands.start_count(), 0);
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
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    dispatcher.commands.blocked_start.set(true);
    let lock = h.lock()?;
    assert!(h.dispatch_once(&lock, &dispatcher).is_err());
    h.state = lock.load_state()?.ok_or("profile history")?;
    assert!(h.state.planning().executions.is_empty());
    assert!(h.state.planning().profiled_work.contains(WORK));
    fs::write(workflow_path, legacy_workflow)?;
    h.config()?.configure_policy(&mut h.policy)?;
    dispatcher.commands.blocked_start.set(false);
    dispatcher.commands.status.replace("idle".into());
    dispatcher.commands.agent.replace("codex".into());
    dispatcher.commands.calls.borrow_mut().clear();
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Skipped);
    assert_eq!(dispatcher.commands.prompt_count(), 0);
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
