use super::*;

#[path = "run_tests/new_starts.rs"]
mod new_starts;
#[path = "run_tests/planning.rs"]
mod planning;
#[path = "run_tests/pr_guards.rs"]
mod pr_guards;
#[path = "run_tests/session_profile.rs"]
mod session_profile;
#[path = "run_tests/worktree_collision.rs"]
mod worktree_collision;

use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, Timestamp};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_runtime::run::{
    AdapterSource, HerdrSource, RunError, RunPolicies, run_pass_with_planning,
};

pub struct Herdr;
impl HerdrSource for Herdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!(
            "../../../../../tests/fixtures/herdr/snapshot_no_agents.json"
        ))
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
    let workflow = fs::read_to_string(h.root.join("config.toml"))?.replace(
        "variables = [",
        "required_variables = [\"pr.head\"]\nvariables = [",
    );
    fs::write(h.root.join("config.toml"), workflow)?;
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
        if let agent_supervisor_domain::EventId::CiRun { conclusion, .. } = event {
            *conclusion = agent_supervisor_domain::CiConclusion::Success;
        }
    }
    let green = agent_supervisor_store::store::DecisionRecord::new_pending(
        agent_supervisor_store::store::DecisionId::parse("green-ci")?,
        agent_supervisor_store::store::DecisionKind::parse("ci_passed")?,
        events,
        agent_supervisor_domain::NonEmptyText::parse("All checks passed; human review expected")?,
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
    assert!(serde_json::from_value::<agent_supervisor_store::store::MachineState>(value).is_err());
    h.state
        .planning_mut()
        .ci_attempts
        .insert("github:acme-corp/service#7".to_owned(), 3);
    assert!(
        serde_json::from_value::<agent_supervisor_store::store::MachineState>(
            serde_json::to_value(&h.state)?
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn a_terminal_step_that_does_not_expect_a_pr_finishes_without_a_missing_pr_alert() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow = fs::read_to_string(h.root.join("config.toml"))?
        .replace("next = {pr_opened = \"wait\"}", "");
    fs::write(h.root.join("config.toml"), workflow)?;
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
    let workflow = fs::read_to_string(h.root.join("config.toml"))?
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
    fs::write(h.root.join("config.toml"), workflow)?;
    h.state.planning_mut().executions.insert(
        WORK.to_owned(),
        agent_supervisor_runtime::run::dispatch::Execution {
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
            completion: None,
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

struct SwitchingSource(std::cell::RefCell<AdapterResult>);
impl AdapterSource for SwitchingSource {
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

fn mutate_github_read(
    base: &AdapterResult,
    omit_tickets: bool,
    has_open_pr: bool,
    partial_errors: Vec<agent_supervisor_domain::PartialError>,
) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut value = serde_json::to_value(base)?;
    if omit_tickets {
        *value.get_mut("tickets").ok_or("tickets")? = serde_json::json!([]);
    } else {
        *value
            .pointer_mut("/tickets/0/has_open_pull_request")
            .ok_or("has_open_pull_request")? = serde_json::json!(has_open_pr);
    }
    *value.get_mut("partial_errors").ok_or("partial_errors")? =
        serde_json::to_value(partial_errors)?;
    Ok(serde_json::from_value(value)?)
}

fn run_minute(
    h: &Harness,
    source: &SwitchingSource,
    dispatcher: &WorkflowDispatcher<Commands>,
    minute: u8,
) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    run_pass_with_planning(
        &h.store,
        Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z")).map_err(RunError::Validation)?,
        &dispatcher.commands,
        &[source],
        &Quota,
        dispatcher,
        &policies,
    )
}

#[test]
fn partial_github_read_defers_missing_pr_alert_until_complete_read() -> TestResult {
    use crate::dispatch::dispatch_support::REPO;
    use agent_supervisor_domain::{
        ErrorCode, Forge, NonEmptyText, PartialError, PartialErrorScope, RepositoryId,
    };

    let h = Harness::new(false)?;
    let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let source = SwitchingSource(std::cell::RefCell::new(initial.clone()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    run_minute(&h, &source, &dispatcher, 0)?;
    assert_eq!(
        run_minute(&h, &source, &dispatcher, 2)?
            .sent_decisions
            .len(),
        1
    );

    dispatcher.commands.completion.set(Some(1));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    *source.0.borrow_mut() = mutate_github_read(
        &initial,
        true,
        false,
        vec![PartialError::new(
            PartialErrorScope::Repository {
                forge: Forge::Github,
                repository: RepositoryId::parse(REPO)?,
            },
            Some(ErrorCode::parse("graphql_partial")?),
            NonEmptyText::parse("Repository read failed")?,
        )],
    )?;
    let partial_report = run_minute(&h, &source, &dispatcher, 4)?;
    assert_eq!(partial_report.partial_errors.len(), 1);
    let partial_state = h.store.load_state()?.ok_or("state")?;
    assert!(
        partial_state
            .adapter_memory(AdapterId::Github)
            .ok_or("adapter memory")?
            .tickets()
            .any(|key| key.as_str() == WORK)
    );
    assert!(
        !partial_state
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(partial_state.planning().incidents.active.is_empty());

    *source.0.borrow_mut() = mutate_github_read(
        &initial,
        false,
        false,
        vec![PartialError::new(
            PartialErrorScope::GithubPullRequests {
                repository: RepositoryId::parse(REPO)?,
            },
            Some(ErrorCode::parse("graphql_partial")?),
            NonEmptyText::parse("PR connection failed")?,
        )],
    )?;
    run_minute(&h, &source, &dispatcher, 5)?;
    let pr_partial = h.store.load_state()?.ok_or("state")?;
    assert!(
        !pr_partial
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(pr_partial.planning().incidents.active.is_empty());

    *source.0.borrow_mut() = mutate_github_read(&initial, false, true, Vec::new())?;
    run_minute(&h, &source, &dispatcher, 6)?;
    let resolved = h.store.load_state()?.ok_or("state")?;
    assert!(
        !resolved
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(resolved.planning().incidents.active.is_empty());
    Ok(())
}

#[test]
fn unrelated_repository_error_does_not_suppress_confirmed_missing_pr_alert() -> TestResult {
    use agent_supervisor_domain::{
        ErrorCode, ExternalId, Forge, NonEmptyText, PartialError, PartialErrorScope, RepositoryId,
        Tracker,
    };

    let h = Harness::new(false)?;
    let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let source = SwitchingSource(std::cell::RefCell::new(initial.clone()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    run_minute(&h, &source, &dispatcher, 0)?;
    assert_eq!(
        run_minute(&h, &source, &dispatcher, 2)?
            .sent_decisions
            .len(),
        1
    );
    dispatcher.commands.completion.set(Some(1));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());

    *source.0.borrow_mut() = mutate_github_read(
        &initial,
        true,
        false,
        vec![PartialError::new(
            PartialErrorScope::Ticket {
                tracker: Tracker::GithubIssues,
                id: ExternalId::parse("work-item")?,
            },
            Some(ErrorCode::parse("graphql_partial")?),
            NonEmptyText::parse("Ticket read failed")?,
        )],
    )?;
    run_minute(&h, &source, &dispatcher, 3)?;
    let ticket_partial = h.store.load_state()?.ok_or("state")?;
    assert!(
        !ticket_partial
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(ticket_partial.planning().incidents.active.is_empty());

    *source.0.borrow_mut() = mutate_github_read(
        &initial,
        false,
        false,
        vec![PartialError::new(
            PartialErrorScope::Repository {
                forge: Forge::Github,
                repository: RepositoryId::parse("acme-corp/other")?,
            },
            Some(ErrorCode::parse("graphql_partial")?),
            NonEmptyText::parse("Unrelated repository failed")?,
        )],
    )?;
    let report = run_minute(&h, &source, &dispatcher, 8)?;
    assert_eq!(report.partial_errors.len(), 1);
    let alerted = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        alerted
            .decisions()
            .iter()
            .filter(|d| d.kind().as_str() == "finished_without_pr")
            .count(),
        1
    );
    assert_eq!(alerted.planning().incidents.active.len(), 1);

    *source.0.borrow_mut() = mutate_github_read(&initial, false, true, Vec::new())?;
    run_minute(&h, &source, &dispatcher, 10)?;
    let after_pr = h.store.load_state()?.ok_or("state")?;
    assert!(
        !after_pr
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(after_pr.planning().incidents.active.is_empty());
    Ok(())
}

#[test]
fn stale_missing_pr_alert_is_retired_when_linked_pr_appears_before_notification_or_incident()
-> TestResult {
    use agent_supervisor_domain::{
        ErrorCode, NonEmptyText, PartialError, PartialErrorScope, RepositoryId,
    };
    use agent_supervisor_runtime::run::{
        DegradedScopes, ReevaluationOutcome, WakeupBatch, WakeupOutcome, evaluate_pending_decision,
    };
    use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

    struct SpyNotifications(Rc<RefCell<Vec<String>>>);
    impl WakeupDispatcher for SpyNotifications {
        fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
            for decision in &batch.decisions {
                self.0
                    .borrow_mut()
                    .push(decision.kind().as_str().to_owned());
            }
            Ok(WakeupOutcome::Sent)
        }
    }

    let h = Harness::new(false)?;
    let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let source = SwitchingSource(RefCell::new(initial.clone()));
    let sent_kinds = Rc::new(RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(SpyNotifications(Rc::clone(&sent_kinds))),
    };
    run_minute(&h, &source, &dispatcher, 0)?;
    assert_eq!(
        run_minute(&h, &source, &dispatcher, 2)?
            .sent_decisions
            .len(),
        1
    );
    dispatcher.commands.completion.set(Some(1));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());

    let alert = seed_stale_missing_pr_alert(&h)?;
    let pr_partial = mutate_github_read(
        &initial,
        false,
        false,
        vec![PartialError::new(
            PartialErrorScope::GithubPullRequests {
                repository: RepositoryId::parse(crate::dispatch::dispatch_support::REPO)?,
            },
            Some(ErrorCode::parse("graphql_partial")?),
            NonEmptyText::parse("PR connection failed")?,
        )],
    )?;
    assert_eq!(
        evaluate_pending_decision(
            &alert,
            AdapterId::Github,
            &DegradedScopes::from_adapter_result(&pr_partial),
            &BTreeMap::from([(AdapterId::Github, pr_partial)]),
        ),
        ReevaluationOutcome::DeferredDegraded
    );

    let with_pr = mutate_github_read(&initial, false, true, Vec::new())?;
    let outcome = evaluate_pending_decision(
        &alert,
        AdapterId::Github,
        &DegradedScopes::from_adapter_result(&with_pr),
        &BTreeMap::from([(AdapterId::Github, with_pr.clone())]),
    );
    assert!(matches!(outcome, ReevaluationOutcome::Obsolete { .. }));

    *source.0.borrow_mut() = with_pr;
    let report = run_minute(&h, &source, &dispatcher, 14)?;
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        !state
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(
        state
            .history()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr"
                && d.status() == DecisionStatus::Obsolete)
    );
    assert!(sent_kinds.borrow().is_empty(), "stale alert was notified");
    assert!(state.planning().incidents.incidents.is_empty());
    assert!(state.planning().incidents.active.is_empty());
    assert!(report.sent_decisions.is_empty());
    Ok(())
}

fn seed_stale_missing_pr_alert(
    h: &Harness,
) -> Result<agent_supervisor_store::store::DecisionRecord, Box<dyn std::error::Error>> {
    let lock = h.lock()?;
    let mut persisted = lock.load_state()?.ok_or("state")?;
    let origin_id = persisted
        .planning()
        .executions
        .get(WORK)
        .ok_or("execution")?
        .decision_id
        .clone();
    let origin = persisted
        .find_decision(&agent_supervisor_store::store::DecisionId::parse(
            &origin_id,
        )?)
        .ok_or("origin")?
        .clone();
    let kind = agent_supervisor_store::store::DecisionKind::parse("finished_without_pr")?;
    let alert_id = agent_supervisor_store::derive_decision_id(&kind, origin.event_ids())?;
    let alert = agent_supervisor_store::store::DecisionRecord::new_pending(
        alert_id,
        kind,
        origin.event_ids().to_vec(),
        agent_supervisor_domain::NonEmptyText::parse("Stale missing PR alert")?,
        Timestamp::parse("2026-12-15T14:03:00Z")?,
    )?;
    persisted.insert_pending_decision(alert.clone())?;
    lock.save_state(&persisted)?;
    lock.release()?;
    Ok(alert)
}
