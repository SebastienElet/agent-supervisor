use agent_supervisor_domain::{AdapterId, CiConclusion, EventId, NonEmptyText};
use agent_supervisor_runtime::run::{RunError, dispatch::Execution};
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord, MachineState};

use super::{
    dispatch_support::{
        harness::{MutableAdapter, run_pass_at},
        minute_ts,
    },
    *,
};

#[test]
fn full_pass_confirms_only_an_observed_start_and_retains_live_unverified_binding() -> TestResult {
    for effective in [false, true] {
        let h = Harness::new(false)?;
        let dispatcher = h.dispatcher()?;
        dispatcher.commands.start_effective.set(effective);
        let source = h.github_source()?;
        let run = |minute: u8| {
            run_pass_at(
                &h,
                minute_ts(14, minute).map_err(|err| RunError::WakeupDispatch {
                    message: err.to_string(),
                })?,
                &dispatcher.commands,
                &[&source],
                &dispatcher,
            )
        };
        run(0)?;
        let result = run(2)?;
        if effective {
            assert_eq!(result.sent_decisions.len(), 1);
        } else {
            assert!(result.sent_decisions.is_empty());
            assert!(
                result
                    .partial_errors
                    .iter()
                    .any(|err| err.message().as_str().contains("start remains unverified")),
                "{:?}",
                result.partial_errors
            );
        }
        let state = h.store.load_state()?.ok_or("state")?;
        let execution = state.planning().executions.get(WORK).ok_or("execution")?;
        assert_eq!(execution.verified, effective);
        assert!(execution.submitted);
        let repeated = run(14)?;
        assert!(repeated.sent_decisions.is_empty());
        assert_eq!(repeated.plan.ok_or("plan")?.capacity.active.used, 1);
        assert_eq!(dispatcher.commands.prompt_count(), 1);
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
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    h.dispatch_once(&lock, &dispatcher)?;
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg.contains("Updated scoped prompt")))
    );
    let workflow = fs::read_to_string(h.root.join("config.toml"))?.replace(
        "variables = [",
        "required_variables = [\"pr.head\"]\nvariables = [",
    );
    fs::write(h.root.join("config.toml"), workflow)?;
    dispatcher.commands.calls.borrow_mut().clear();
    assert!(h.dispatch_once(&lock, &dispatcher).is_err());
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
        if let EventId::CiRun { conclusion, .. } = event {
            *conclusion = CiConclusion::Success;
        }
    }
    let green = DecisionRecord::new_pending(
        DecisionId::parse("green-ci")?,
        DecisionKind::parse("ci_passed")?,
        events,
        NonEmptyText::parse("All checks passed; human review expected")?,
        now()?,
    )?;
    let id = green.id().clone();
    h.state.insert_pending_decision(green)?;
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    dispatcher.recover(&lock, &mut h.state, &now()?)?;
    assert_eq!(
        h.state.find_decision(&id).ok_or("green decision")?.status(),
        DecisionStatus::Obsolete
    );
    assert_eq!(dispatcher.commands.prompt_count(), 0);
    Ok(())
}

#[test]
fn persisted_execution_rejects_an_invalid_submission_or_attempt_count() -> TestResult {
    let mut h = Harness::new(false)?;
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    h.dispatch_once(&lock, &dispatcher)?;
    let mut value = serde_json::to_value(&h.state)?;
    *value
        .pointer_mut("/planning/executions/acme-corp~1service#1/submitted")
        .ok_or("execution")? = serde_json::json!(false);
    assert!(serde_json::from_value::<MachineState>(value).is_err());
    h.state
        .planning_mut()
        .ci_attempts
        .insert("github:acme-corp/service#7".to_owned(), 3);
    assert!(serde_json::from_value::<MachineState>(serde_json::to_value(&h.state)?).is_err());
    Ok(())
}

#[test]
fn a_terminal_step_that_does_not_expect_a_pr_finishes_without_a_missing_pr_alert() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow = fs::read_to_string(h.root.join("config.toml"))?
        .replace("next = {pr_opened = \"wait\"}", "");
    fs::write(h.root.join("config.toml"), workflow)?;
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    h.dispatch_once(&lock, &dispatcher)?;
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
    let workflow = fs::read_to_string(h.root.join("config.toml"))?
        .replace(
            "on = [\"ticket_ready\", \"ci_failed\", \"resume\"]",
            "on = [\"ticket_ready\"]",
        )
        .replace(
            "action = \"wait\"",
            "action = \"wait\"\nnext = {ci_failed = \"start\"}",
        )
        .replace(
            "[workflows.ticket.steps.wait]",
            "[workflows.ticket.steps.wait]\nmax_visits = 3",
        );
    fs::write(h.root.join("config.toml"), workflow)?;
    h.state.planning_mut().executions.insert(
        WORK.to_owned(),
        Execution {
            profile: None,
            decision_id: "launch-1".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term-1".to_owned(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Sent);
    Ok(())
}

#[test]
fn several_failed_checks_on_one_pr_launch_exactly_one_step_per_pass() -> TestResult {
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
    let source = MutableAdapter::new(serde_json::from_value(initial)?);
    let dispatcher = h.dispatcher()?;
    run_pass_at(&h, now()?, &Herdr, &[&source], &dispatcher)?;
    source.set(serde_json::from_value(red)?);
    let result = run_pass_at(&h, minute_ts(14, 2)?, &Herdr, &[&source], &dispatcher)?;
    assert_eq!(result.sent_decisions.len(), 1);
    assert_eq!(result.pending_decisions.len(), 1);
    assert_eq!(dispatcher.commands.prompt_count(), 1);
    Ok(())
}

#[test]
fn rejected_agent_start_releases_capacity_and_a_later_pass_can_retry() -> TestResult {
    let h = Harness::new(false)?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    dispatcher.commands.reject_start.set(true);
    let source = h.github_source()?;
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    let failed_pass = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert!(failed_pass.sent_decisions.is_empty());
    assert!(
        failed_pass
            .partial_errors
            .iter()
            .any(|err| err.message().as_str().contains("start rejected")),
        "{:?}",
        failed_pass.partial_errors
    );
    let failed = h.store.load_state()?.ok_or("state")?;
    assert!(failed.planning().executions.is_empty());
    assert!(failed.planning().wakeups.is_empty());
    assert!(!failed.planning().retry_after.is_empty());
    assert!(!dispatcher.commands.exists.get());
    dispatcher.commands.reject_start.set(false);
    assert!(
        run_pass_at(
            &h,
            minute_ts(14, 3)?,
            &dispatcher.commands,
            &[&source],
            &dispatcher
        )?
        .sent_decisions
        .is_empty()
    );
    assert_eq!(
        run_pass_at(
            &h,
            minute_ts(14, 8)?,
            &dispatcher.commands,
            &[&source],
            &dispatcher
        )?
        .sent_decisions
        .len(),
        1
    );
    let retried = h.store.load_state()?.ok_or("state")?;
    assert!(
        retried
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|e| e.verified)
    );
    Ok(())
}
