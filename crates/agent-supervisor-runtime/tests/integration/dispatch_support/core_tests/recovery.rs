use std::fs;

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_runtime::run::WakeupOutcome;
use agent_supervisor_store::store::DecisionStatus;

use super::*;

#[test]
fn a_sent_prompt_does_not_confirm_a_start_and_restart_never_replays_it() -> TestResult {
    let mut h = Harness::new(false)?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.start_effective.set(false);
    let lock = h.lock()?;
    assert!(h.dispatch_once(&lock, &dispatcher).is_err());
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
    assert!(recovered.decisions().iter().any(|decision| {
        decision.id().as_str() == "launch-1" && decision.status() == DecisionStatus::Sent
    }));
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
            .map(NonEmptyText::as_str),
        Some("Agent start verified")
    );
    assert_eq!(dispatcher.commands.prompt_count(), 1);
    Ok(())
}

#[test]
fn timeout_after_effective_submission_recovers_without_a_duplicate_launch() -> TestResult {
    let mut h = Harness::new(false)?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.disconnect.set(true);
    let lock = h.lock()?;
    assert!(h.dispatch_once(&lock, &dispatcher).is_err());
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
    assert_eq!(dispatcher.commands.prompt_count(), 1);
    Ok(())
}

#[test]
fn finish_without_expected_pr_is_reported_once_and_green_wait_is_silent() -> TestResult {
    let mut h = Harness::new(false)?;
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    h.dispatch_once(&lock, &dispatcher)?;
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
    let confirmed_at = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let repeated_at = Timestamp::parse("2026-12-15T14:07:00Z")?;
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
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Skipped);
    assert!(dispatcher.commands.calls.borrow().is_empty());
    Ok(())
}
