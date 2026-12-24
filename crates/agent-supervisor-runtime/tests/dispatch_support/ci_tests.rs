use super::*;

#[test]
fn classifies_external_failures_and_code_errors_without_guessing_unknowns() {
    assert_eq!(
        classify_failure("503 Service unavailable"),
        FailureClass::Infrastructure
    );
    assert_eq!(
        classify_failure("runner has lost communication"),
        FailureClass::Infrastructure
    );
    assert_eq!(
        classify_failure("test failed: assertion mismatch"),
        FailureClass::Code
    );
    assert_eq!(
        classify_failure("error[E0308]: mismatched types"),
        FailureClass::Code
    );
    assert_eq!(
        classify_failure("Process exited with code 1"),
        FailureClass::Unknown
    );
    assert_eq!(
        classify_failure("test failed: failed to download dependency"),
        FailureClass::Infrastructure
    );
}

#[test]
fn stale_failure_never_launches_and_outages_do_not_consume_fix_attempts() -> TestResult {
    for mode in ["check_head", "pr_head", "outage", "unknown"] {
        let mut h = Harness::new(true)?;
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        match mode {
            "check_head" => *dispatcher.commands.check_head.borrow_mut() = "b".repeat(40),
            "pr_head" => *dispatcher.commands.pr_head.borrow_mut() = "b".repeat(40),
            "outage" => {
                "503 service unavailable"
                    .clone_into(&mut dispatcher.commands.evidence.borrow_mut());
            }
            _ => *dispatcher.commands.evidence.borrow_mut() = "unknown failure".to_owned(),
        }
        let lock = h.lock()?;
        let result = dispatcher.dispatch_planned(
            &lock,
            &mut h.state,
            &h.batch,
            &[h.candidate.clone()],
            &h.policy,
        );
        if mode.ends_with("head") {
            assert!(result.is_err());
        } else {
            assert_eq!(result?.0, WakeupOutcome::Skipped);
        }
        assert!(h.state.planning().ci_attempts.is_empty());
        assert!(
            !dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
        );
    }
    Ok(())
}

#[test]
fn deduplicates_failure_per_pr_and_commit_and_caps_fixes_at_two_across_restart() -> TestResult {
    let mut h = Harness::new(true)?;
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
        WakeupOutcome::Sent
    );
    *dispatcher.commands.status.borrow_mut() = "idle".to_owned();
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
    let observed = h
        .state
        .adapter(agent_supervisor_domain::AdapterId::Github)
        .ok_or("adapter")?
        .clone();
    for check in [11, 12] {
        let mut events = h
            .batch
            .decisions
            .first()
            .ok_or("decision")?
            .event_ids()
            .to_vec();
        for event in &mut events {
            if let agent_supervisor_domain::EventId::CiRun { ci_id, .. } = event {
                *ci_id = agent_supervisor_domain::ExternalId::parse(check.to_string())?;
            }
        }
        let decision = agent_supervisor_store::store::DecisionRecord::new_pending(
            agent_supervisor_store::store::DecisionId::parse(format!("fix-{check}"))?,
            agent_supervisor_store::store::DecisionKind::parse("ci_failure")?,
            events,
            agent_supervisor_domain::NonEmptyText::parse("New failure")?,
            now()?,
        )?;
        h.batch.decisions = vec![decision];
        h.state = lock.load_state()?.ok_or("state")?;
        h.state.upsert_adapter(observed.clone());
        h.state
            .insert_pending_decision(h.batch.decisions.first().ok_or("decision")?.clone())?;
        let result = dispatcher
            .dispatch_planned(
                &lock,
                &mut h.state,
                &h.batch,
                &[h.candidate.clone()],
                &h.policy,
            )?
            .0;
        assert_eq!(
            result,
            if check == 11 {
                WakeupOutcome::Sent
            } else {
                WakeupOutcome::Skipped
            }
        );
        lock.save_state(&h.state)?;
        *dispatcher.commands.status.borrow_mut() = "idle".to_owned();
    }
    assert_eq!(
        h.state.planning().ci_attempts.values().copied().sum::<u8>(),
        2
    );
    assert!(
        h.state
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "ci_intervention")
    );
    Ok(())
}

#[test]
fn a_new_head_is_a_distinct_failure_but_does_not_reset_the_pr_attempt_limit() -> TestResult {
    let mut h = Harness::new(true)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    for (index, letter) in ['a', 'b', 'c'].into_iter().enumerate() {
        let head = letter.to_string().repeat(40);
        let mut adapter = serde_json::to_value(
            h.state
                .adapter(agent_supervisor_domain::AdapterId::Github)
                .ok_or("adapter")?,
        )?;
        *adapter
            .pointer_mut("/pull_requests/0/head_sha")
            .ok_or("head")? = serde_json::json!(head);
        h.state.upsert_adapter(serde_json::from_value(adapter)?);
        let mut events = h
            .batch
            .decisions
            .first()
            .ok_or("decision")?
            .event_ids()
            .to_vec();
        for event in &mut events {
            if let agent_supervisor_domain::EventId::PullRequestHead { head_sha, .. } = event {
                *head_sha = agent_supervisor_domain::CommitSha::parse(&head)?;
            }
        }
        let decision = agent_supervisor_store::store::DecisionRecord::new_pending(
            agent_supervisor_store::store::DecisionId::parse(format!("head-fix-{index}"))?,
            agent_supervisor_store::store::DecisionKind::parse("ci_failure")?,
            events,
            agent_supervisor_domain::NonEmptyText::parse("Current-head failure")?,
            now()?,
        )?;
        h.candidate.id = decision.id().to_string();
        h.state.insert_pending_decision(decision.clone())?;
        h.batch.decisions = vec![decision];
        dispatcher
            .commands
            .check_head
            .borrow_mut()
            .clone_from(&head);
        dispatcher.commands.pr_head.borrow_mut().clone_from(&head);
        "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
        let result = dispatcher
            .dispatch_planned(
                &lock,
                &mut h.state,
                &h.batch,
                &[h.candidate.clone()],
                &h.policy,
            )?
            .0;
        assert_eq!(
            result,
            if index < 2 {
                WakeupOutcome::Sent
            } else {
                WakeupOutcome::Skipped
            }
        );
    }
    assert_eq!(
        h.state.planning().ci_attempts.values().copied().sum::<u8>(),
        2
    );
    assert_eq!(h.state.planning().ci_failures.len(), 3);
    Ok(())
}

#[test]
fn a_ci_worktree_is_created_from_the_verified_pr_head() -> TestResult {
    let mut h = Harness::new(true)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    let lock = h.lock()?;
    dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;
    assert!(dispatcher.commands.calls.borrow().iter().any(|(_, args)| {
        args.get(1).is_some_and(|command| command == "create")
            && args
                .windows(2)
                .any(|pair| pair == ["--base", dispatch_support::SHA])
    }));
    Ok(())
}

struct RecordingNotifications(
    std::rc::Rc<std::cell::RefCell<Vec<agent_supervisor_runtime::run::WakeupBatch>>>,
);

impl WakeupDispatcher for RecordingNotifications {
    fn dispatch(
        &self,
        batch: &agent_supervisor_runtime::run::WakeupBatch,
    ) -> Result<WakeupOutcome, agent_supervisor_runtime::run::RunError> {
        self.0.borrow_mut().push(batch.clone());
        Ok(WakeupOutcome::Sent)
    }
}

fn configure_fix_ci_workflow(root: &std::path::Path) -> TestResult {
    fs::write(
        root.join("prompts/fix_ci.md"),
        "Fix CI on {{repo}} at {{pr.head}}",
    )?;
    fs::write(
        root.join("workflows.toml"),
        r#"version = 1
skills = ["implement", "tdd"]
[global.defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready", "resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
next = {pr_opened = "wait"}
[workflows.ticket.steps.fix_ci]
on = ["ci_failed"]
priority = 80
action = "agent"
prompt = "prompts/fix_ci.md"
skills = ["tdd"]
variables = ["repo", "pr.head"]
[workflows.ticket.steps.wait]
on = ["ci_passed"]
priority = 0
action = "wait"
next = {ci_failed = "fix_ci"}
"#,
    )?;
    Ok(())
}

fn pr_adapter_with_head(
    base: &agent_supervisor_domain::AdapterResult,
    head_sha: &str,
    check_id: &str,
    status: &str,
    conclusion: Option<&str>,
) -> Result<agent_supervisor_domain::AdapterResult, Box<dyn std::error::Error>> {
    let mut value = serde_json::to_value(base)?;
    *value
        .pointer_mut("/tickets/0/has_open_pull_request")
        .ok_or("ticket")? = serde_json::json!(true);
    *value
        .pointer_mut("/pull_requests/0/head_sha")
        .ok_or("head_sha")? = serde_json::json!(head_sha);
    *value
        .pointer_mut("/pull_requests/0/ci_runs")
        .ok_or("ci_runs")? = serde_json::json!([{
        "id": check_id,
        "name": "test",
        "attempt": 1,
        "status": status,
        "conclusion": conclusion,
        "updated_at": "2026-12-15T14:05:00Z"
    }]);
    Ok(serde_json::from_value(value)?)
}

fn pending_ci_intervention(
    id: &str,
    events: Vec<agent_supervisor_domain::EventId>,
    summary: &str,
) -> Result<agent_supervisor_store::store::DecisionRecord, Box<dyn std::error::Error>> {
    Ok(agent_supervisor_store::store::DecisionRecord::new_pending(
        agent_supervisor_store::store::DecisionId::parse(id)?,
        agent_supervisor_store::store::DecisionKind::parse("ci_intervention")?,
        events,
        agent_supervisor_domain::NonEmptyText::parse(summary)?,
        now()?,
    )?)
}

fn insert_pending_intervention(
    h: &Harness,
    id: &str,
    events: Vec<agent_supervisor_domain::EventId>,
    summary: &str,
    configure: impl FnOnce(&mut agent_supervisor_store::store::MachineState) -> TestResult,
) -> Result<agent_supervisor_store::store::DecisionId, Box<dyn std::error::Error>> {
    let intervention_id = agent_supervisor_store::store::DecisionId::parse(id)?;
    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    state.insert_pending_decision(pending_ci_intervention(
        intervention_id.as_str(),
        events,
        summary,
    )?)?;
    configure(&mut state)?;
    lock.save_state(&state)?;
    lock.release()?;
    Ok(intervention_id)
}

fn superseded_head_source(
    mode: &str,
    initial_adapter: &agent_supervisor_domain::AdapterResult,
    baseline_source: run_tests::Source,
    workflow_dispatcher: &WorkflowDispatcher<Commands>,
) -> Result<run_tests::Source, Box<dyn std::error::Error>> {
    let new_head = "b".repeat(40);
    match mode {
        "adapter_in_progress" | "webhook_only_adapter_head" => Ok(run_tests::Source(
            pr_adapter_with_head(initial_adapter, &new_head, "11", "in_progress", None)?,
        )),
        "adapter_completed" => Ok(run_tests::Source(pr_adapter_with_head(
            initial_adapter,
            &new_head,
            "11",
            "completed",
            Some("success"),
        )?)),
        "live_pr_head" => {
            workflow_dispatcher
                .commands
                .pr_head
                .borrow_mut()
                .clone_from(&new_head);
            Ok(baseline_source)
        }
        _ => {
            workflow_dispatcher
                .commands
                .check_head
                .borrow_mut()
                .clone_from(&new_head);
            Ok(baseline_source)
        }
    }
}

fn assert_superseded_head_mode(mode: &str) -> TestResult {
    let h = Harness::new(true)?;
    let notifications = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let workflow_dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(RecordingNotifications(std::rc::Rc::clone(&notifications))),
    };
    let webhook_only = RecordingNotifications(std::rc::Rc::clone(&notifications));
    let initial_adapter = h
        .state
        .adapter(agent_supervisor_domain::AdapterId::Github)
        .ok_or("adapter")?
        .clone();
    let initial_events = h
        .batch
        .decisions
        .first()
        .ok_or("decision")?
        .event_ids()
        .to_vec();
    let policies = agent_supervisor_runtime::run::RunPolicies {
        planning: h.policy.clone(),
        ..agent_supervisor_runtime::run::RunPolicies::default()
    };
    let baseline_source = run_tests::Source(pr_adapter_with_head(
        &initial_adapter,
        dispatch_support::SHA,
        "10",
        "completed",
        Some("failure"),
    )?);
    let active_dispatcher: &dyn WakeupDispatcher = if mode == "webhook_only_adapter_head" {
        &webhook_only
    } else {
        &workflow_dispatcher
    };
    agent_supervisor_runtime::run::run_pass_with_planning(
        &h.store,
        now()?,
        &run_tests::Herdr,
        &[&baseline_source],
        &Quota,
        active_dispatcher,
        &policies,
    )?;
    let intervention_id = insert_pending_intervention(
        &h,
        "ci-int-stale",
        initial_events,
        "Two CI fix attempts exhausted; human intervention required",
        |state| {
            state
                .planning_mut()
                .ci_attempts
                .insert("github:acme-corp/service#7".to_owned(), 2);
            Ok(())
        },
    )?;
    let next_source = superseded_head_source(
        mode,
        &initial_adapter,
        baseline_source,
        &workflow_dispatcher,
    )?;
    let report = agent_supervisor_runtime::run::run_pass_with_planning(
        &h.store,
        agent_supervisor_domain::Timestamp::parse("2026-12-15T14:02:00Z")?,
        &run_tests::Herdr,
        &[&next_source],
        &Quota,
        active_dispatcher,
        &policies,
    )?;
    assert!(notifications.borrow().is_empty(), "{mode}");
    assert!(report.obsoleted_decisions.contains(&intervention_id));
    let persisted = h.store.load_state()?.ok_or("persisted")?;
    assert!(persisted.active_decision(&intervention_id).is_none());
    assert_eq!(
        persisted
            .historical_decision(&intervention_id)
            .map(agent_supervisor_store::store::DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn superseded_pr_head_obsoletes_ci_intervention_without_sending_webhook() -> TestResult {
    for mode in [
        "adapter_in_progress",
        "adapter_completed",
        "live_pr_head",
        "live_check_head",
        "webhook_only_adapter_head",
    ] {
        assert_superseded_head_mode(mode)?;
    }
    Ok(())
}

#[test]
fn local_fix_ci_handles_code_failures_without_webhook_and_escalates_at_retry_limit() -> TestResult {
    let mut h = Harness::new(true)?;
    configure_fix_ci_workflow(&h.root)?;
    h.config()?.configure_policy(&mut h.policy)?;
    let notifications = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(RecordingNotifications(std::rc::Rc::clone(&notifications))),
    };
    let initial_adapter = h
        .state
        .adapter(agent_supervisor_domain::AdapterId::Github)
        .ok_or("adapter")?
        .clone();
    let policies = agent_supervisor_runtime::run::RunPolicies {
        planning: h.policy.clone(),
        ..agent_supervisor_runtime::run::RunPolicies::default()
    };
    let baseline = run_tests::Source(pr_adapter_with_head(
        &initial_adapter,
        dispatch_support::SHA,
        "10",
        "in_progress",
        None,
    )?);
    agent_supervisor_runtime::run::run_pass_with_planning(
        &h.store,
        now()?,
        &dispatcher.commands,
        &[&baseline],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    for (attempt, (letter, check_id, minute)) in
        [('a', "10", 2u8), ('b', "11", 15u8), ('c', "12", 28u8)]
            .into_iter()
            .enumerate()
    {
        let head = letter.to_string().repeat(40);
        dispatcher
            .commands
            .check_head
            .borrow_mut()
            .clone_from(&head);
        dispatcher.commands.pr_head.borrow_mut().clone_from(&head);
        "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
        let source = run_tests::Source(pr_adapter_with_head(
            &initial_adapter,
            &head,
            check_id,
            "completed",
            Some("failure"),
        )?);
        let report = agent_supervisor_runtime::run::run_pass_with_planning(
            &h.store,
            agent_supervisor_domain::Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))?,
            &dispatcher.commands,
            &[&source],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        if attempt < 2 {
            assert_eq!(report.sent_decisions.len(), 1);
            assert!(notifications.borrow().is_empty());
            continue;
        }
        assert!(report.sent_decisions.is_empty());
        assert!(notifications.borrow().is_empty());
        let escalated = agent_supervisor_runtime::run::run_pass_with_planning(
            &h.store,
            agent_supervisor_domain::Timestamp::parse("2026-12-15T14:40:00Z")?,
            &dispatcher.commands,
            &[&source],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        assert_eq!(notifications.borrow().len(), 1);
        assert_eq!(escalated.counters.wakeups, 1);
    }
    let prompts = dispatcher
        .commands
        .calls
        .borrow()
        .iter()
        .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
        .count();
    assert_eq!(prompts, 2);
    Ok(())
}

fn configure_intervention_mode(
    h: &mut Harness,
    dispatcher: &WorkflowDispatcher<Commands>,
    mode: &str,
) -> TestResult {
    if mode == "no_local_ci_failed_agent_step" {
        let body = fs::read_to_string(h.root.join("workflows.toml"))?.replace(
            "action = \"agent\"\nprompt = \"prompts/fix_ci.md\"",
            "action = \"human\"",
        );
        fs::write(h.root.join("workflows.toml"), body)?;
    } else if mode == "max_visits_reached" {
        let body = fs::read_to_string(h.root.join("workflows.toml"))?.replace(
            "[workflows.ticket.steps.fix_ci]",
            "[workflows.ticket.steps.fix_ci]\nmax_visits = 1",
        );
        fs::write(h.root.join("workflows.toml"), body)?;
    } else if mode == "observe_only_repo" {
        for rule in h.policy.repositories.values_mut() {
            rule.policy = agent_supervisor_planning::RepositoryPolicy::Observe;
        }
    }
    h.config()?.configure_policy(&mut h.policy)?;
    if matches!(
        mode,
        "infrastructure_outage"
            | "local_fix_with_active_execution"
            | "pending_local_ci_failure_same_pr"
    ) {
        "503 service unavailable".clone_into(&mut dispatcher.commands.evidence.borrow_mut());
    } else if mode == "unknown_failure" {
        "unknown failure".clone_into(&mut dispatcher.commands.evidence.borrow_mut());
    }
    if mode == "local_fix_with_active_execution" {
        "working".clone_into(&mut dispatcher.commands.status.borrow_mut());
    }
    Ok(())
}

fn apply_intervention_state(
    state: &mut agent_supervisor_store::store::MachineState,
    mode: &str,
    events: Vec<agent_supervisor_domain::EventId>,
) -> TestResult {
    if mode == "pending_local_ci_failure_same_pr" {
        state.insert_pending_decision(
            agent_supervisor_store::store::DecisionRecord::new_pending(
                agent_supervisor_store::store::DecisionId::parse("ci-fail-local")?,
                agent_supervisor_store::store::DecisionKind::parse("ci_failure")?,
                events,
                agent_supervisor_domain::NonEmptyText::parse("Pending local CI fix")?,
                now()?,
            )?,
        )?;
    } else if mode == "retry_limit_reached" {
        state
            .planning_mut()
            .ci_attempts
            .insert("github:acme-corp/service#7".to_owned(), 2);
    } else if mode == "max_visits_reached" {
        state
            .planning_mut()
            .step_visits
            .insert("pr:github:acme-corp/service#7:ticket:fix_ci".to_owned(), 1);
    } else if mode == "local_fix_with_active_execution" {
        state.planning_mut().executions.insert(
            "pr:github:acme-corp/service#7".to_owned(),
            agent_supervisor_runtime::run::dispatch::Execution {
                profile: None,
                decision_id: "ci-fix-running".to_owned(),
                workflow: "ticket".to_owned(),
                step: "fix_ci".to_owned(),
                terminal_id: "term-1".to_owned(),
                before_seq: 0,
                before_completion: None,
                submitted: true,
                verified: true,
                expects_pr: false,
            },
        );
    }
    Ok(())
}

fn assert_intervention_escalation_mode(mode: &str, expect_webhook: bool) -> TestResult {
    let mut h = Harness::new(true)?;
    configure_fix_ci_workflow(&h.root)?;
    let notifications = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(RecordingNotifications(std::rc::Rc::clone(&notifications))),
    };
    configure_intervention_mode(&mut h, &dispatcher, mode)?;
    let initial_adapter = h
        .state
        .adapter(agent_supervisor_domain::AdapterId::Github)
        .ok_or("adapter")?
        .clone();
    let initial_events = h
        .batch
        .decisions
        .first()
        .ok_or("decision")?
        .event_ids()
        .to_vec();
    let policies = agent_supervisor_runtime::run::RunPolicies {
        planning: h.policy.clone(),
        ..agent_supervisor_runtime::run::RunPolicies::default()
    };
    let source = run_tests::Source(pr_adapter_with_head(
        &initial_adapter,
        dispatch_support::SHA,
        "10",
        "completed",
        Some("failure"),
    )?);
    agent_supervisor_runtime::run::run_pass_with_planning(
        &h.store,
        now()?,
        &dispatcher.commands,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    insert_pending_intervention(
        &h,
        "ci-int-check",
        initial_events.clone(),
        "CI intervention check",
        |state| apply_intervention_state(state, mode, initial_events),
    )?;
    let _report = agent_supervisor_runtime::run::run_pass_with_planning(
        &h.store,
        agent_supervisor_domain::Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(
        !notifications.borrow().is_empty(),
        expect_webhook,
        "{mode}: unexpected webhook delivery state"
    );
    Ok(())
}

#[test]
fn pending_ci_intervention_suppresses_when_local_fix_ci_can_handle_and_escalates_when_blocked()
-> TestResult {
    for (mode, expect_webhook) in [
        ("local_code_fix_available", false),
        ("local_fix_with_active_execution", false),
        ("pending_local_ci_failure_same_pr", false),
        ("infrastructure_outage", true),
        ("unknown_failure", true),
        ("retry_limit_reached", true),
        ("max_visits_reached", true),
        ("no_local_ci_failed_agent_step", true),
        ("observe_only_repo", true),
    ] {
        assert_intervention_escalation_mode(mode, expect_webhook)?;
    }
    Ok(())
}
