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

fn assert_no_checkout_mutation(calls: &[(String, Vec<String>)], label: &str) {
    assert!(
        !calls.iter().any(|(program, args)| {
            (program == "git"
                && args.get(2).is_some_and(|cmd| {
                    matches!(
                        cmd.as_str(),
                        "checkout" | "reset" | "pull" | "clean" | "stash"
                    )
                }))
                || (program == "herdr" && args.get(1).is_some_and(|cmd| cmd == "remove"))
        }),
        "{label}: deferral must preserve local changes"
    );
}

#[test]
fn reused_session_defers_ci_fix_when_local_head_differs_from_expected_pr_head() -> TestResult {
    let head_a = dispatch_support::SHA;
    let head_b = "b".repeat(40);
    let cases = [
        (
            "remote_pr_head_changed",
            head_a,
            head_b.as_str(),
            head_a,
            None,
            0,
            0,
        ),
        (
            "matching_reused_checkout",
            head_a,
            head_a,
            head_a,
            Some(WakeupOutcome::Sent),
            1,
            1,
        ),
        (
            "stale_reused_checkout",
            head_a,
            head_a,
            head_b.as_str(),
            Some(WakeupOutcome::Skipped),
            0,
            0,
        ),
    ];
    for (
        label,
        check,
        live_pr,
        local_head,
        expected_outcome,
        expected_prompts,
        expected_attempts,
    ) in cases
    {
        let mut h = Harness::new(true)?;
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        check.clone_into(&mut dispatcher.commands.check_head.borrow_mut());
        live_pr.clone_into(&mut dispatcher.commands.pr_head.borrow_mut());
        *dispatcher.commands.local_head.borrow_mut() = Ok(local_head.to_owned());
        *dispatcher.commands.checkout_path.borrow_mut() =
            Some("/tmp/worktrees/service/issue-1-workflow".to_owned());
        let lock = h.lock()?;
        let result = dispatcher.dispatch_planned(
            &lock,
            &mut h.state,
            &h.batch,
            &[h.candidate.clone()],
            &h.policy,
        );
        if let Some(outcome) = expected_outcome {
            assert_eq!(result?.0, outcome, "{label}");
        } else {
            assert!(result.is_err(), "{label}");
        }
        let calls = dispatcher.commands.calls.borrow();
        let prompts = calls
            .iter()
            .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
            .count();
        assert_eq!(prompts, expected_prompts, "{label}");
        assert_eq!(
            h.state.planning().ci_attempts.values().copied().sum::<u8>(),
            expected_attempts,
            "{label}"
        );
        if expected_outcome.is_some() {
            assert!(
                calls.iter().any(|(program, args)| {
                    program == "git"
                        && args
                            == &[
                                "-C",
                                "/tmp/worktrees/service/issue-1-workflow",
                                "rev-parse",
                                "--verify",
                                "HEAD^{commit}",
                            ]
                }),
                "{label}: expected exact terminal checkout HEAD query"
            );
        }
        if expected_outcome == Some(WakeupOutcome::Skipped) {
            assert!(h.state.planning().ci_failures.is_empty(), "{label}");
            assert!(h.state.planning().step_visits.is_empty(), "{label}");
            assert_no_checkout_mutation(&calls, label);
        }
    }
    Ok(())
}

fn assert_new_ci_session_case(
    label: &str,
    open_existing: bool,
    local_head: Result<String, String>,
    late_remote_head: Option<String>,
    expected_outcome: Option<WakeupOutcome>,
) -> TestResult {
    let mut h = Harness::new(true)?;
    let commands = if open_existing {
        Commands {
            worktrees:
                "worktree /tmp/worktrees/service/issue-1-workflow\0HEAD abc\0branch refs/heads/issue-1-workflow\0\0"
                    .to_owned(),
            creation: serde_json::json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
            ..Commands::default()
        }
    } else {
        Commands::default()
    };
    commands.exists.set(false);
    commands.has_agent.set(false);
    *commands.local_head.borrow_mut() = local_head;
    *commands.checkout_path.borrow_mut() =
        Some("/tmp/worktrees/service/issue-1-workflow".to_owned());
    if let Some(remote_head) = late_remote_head {
        commands.pr_head_responses.borrow_mut().extend([
            dispatch_support::SHA.to_owned(),
            dispatch_support::SHA.to_owned(),
            remote_head,
        ]);
    }
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    let result = dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    );
    if let Some(outcome) = expected_outcome {
        assert_eq!(result?.0, outcome, "{label}");
    } else {
        let err = result.err().ok_or("expected remote head error")?;
        assert!(
            err.to_string()
                .contains("PR head changed before prompt submission"),
            "{label}: {err}"
        );
    }
    let calls = dispatcher.commands.calls.borrow();
    let prompts = calls
        .iter()
        .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
        .count();
    let expected_count = usize::from(expected_outcome == Some(WakeupOutcome::Sent));
    assert_eq!(prompts, expected_count, "{label}");
    assert_eq!(
        usize::from(h.state.planning().ci_attempts.values().copied().sum::<u8>()),
        expected_count,
        "{label}"
    );
    assert_no_checkout_mutation(&calls, label);
    Ok(())
}

#[test]
fn new_ci_sessions_verify_local_head_and_preserve_remote_head_control() -> TestResult {
    let head_a = dispatch_support::SHA;
    let head_b = "b".repeat(40);
    for (label, open_existing, local_head, late_remote_head, expected_outcome) in [
        (
            "created_matching",
            false,
            Ok(head_a.to_owned()),
            None,
            Some(WakeupOutcome::Sent),
        ),
        (
            "created_stale",
            false,
            Ok(head_b.clone()),
            None,
            Some(WakeupOutcome::Skipped),
        ),
        (
            "created_unverifiable",
            false,
            Err("git rev-parse failed".to_owned()),
            None,
            Some(WakeupOutcome::Skipped),
        ),
        (
            "created_remote_changed",
            false,
            Ok(head_a.to_owned()),
            Some(head_b.clone()),
            None,
        ),
        (
            "opened_stale",
            true,
            Ok(head_b),
            None,
            Some(WakeupOutcome::Skipped),
        ),
        (
            "opened_matching",
            true,
            Ok(head_a.to_owned()),
            None,
            Some(WakeupOutcome::Sent),
        ),
    ] {
        assert_new_ci_session_case(
            label,
            open_existing,
            local_head,
            late_remote_head,
            expected_outcome,
        )?;
    }
    Ok(())
}

fn snapshot_json(
    workspaces: &serde_json::Value,
    panes: &serde_json::Value,
    agents: &serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "result": {
            "snapshot": {
                "workspaces": workspaces,
                "panes": panes,
                "agents": agents,
            }
        }
    })
}

fn configure_unverifiable_mode(commands: &Commands, mode: &str) {
    let head_a = dispatch_support::SHA;
    let head_b = "b".repeat(40);
    let checkout = "/tmp/worktrees/service/issue-1-workflow";
    let ok_ws =
        serde_json::json!([{"workspace_id": "w1", "worktree": {"checkout_path": checkout}}]);
    let ok_panes =
        serde_json::json!([{"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"}]);
    let ok_agents = serde_json::json!([{"terminal_id": "term-1", "pane_id": "pane-1", "agent": "codex", "agent_status": "idle", "state_change_seq": 1, "completion_seq": null}]);
    let ok_snapshot = snapshot_json(&ok_ws, &ok_panes, &ok_agents);
    let queue_final_snapshot = |final_response: Result<serde_json::Value, String>| {
        commands.snapshot_responses.borrow_mut().extend([
            Ok(ok_snapshot.clone()),
            Ok(ok_snapshot.clone()),
            final_response,
        ]);
    };
    match mode {
        "git_error" => {
            *commands.local_head.borrow_mut() = Err("fatal: not a git repository".to_owned());
        }
        "invalid_sha" => *commands.local_head.borrow_mut() = Ok("abc1234".to_owned()),
        "empty_sha" => *commands.local_head.borrow_mut() = Ok(String::new()),
        "snapshot_error" => queue_final_snapshot(Err("herdr snapshot timed out".to_owned())),
        "missing_checkout_path" => queue_final_snapshot(Ok(snapshot_json(
            &serde_json::json!([{"workspace_id": "w1"}]),
            &ok_panes,
            &ok_agents,
        ))),
        "relative_checkout_path" => queue_final_snapshot(Ok(snapshot_json(
            &serde_json::json!([{"workspace_id": "w1", "worktree": {"checkout_path": "relative/checkout"}}]),
            &ok_panes,
            &ok_agents,
        ))),
        "ambiguous_pane" => queue_final_snapshot(Ok(snapshot_json(
            &ok_ws,
            &serde_json::json!([
                {"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"},
                {"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"}
            ]),
            &ok_agents,
        ))),
        "mismatched_pane_id" => queue_final_snapshot(Ok(snapshot_json(
            &ok_ws,
            &serde_json::json!([{"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-2"}]),
            &serde_json::json!([{"terminal_id": "term-1", "pane_id": "pane-2", "agent": "codex", "agent_status": "idle", "state_change_seq": 1, "completion_seq": null}]),
        ))),
        "terminal_became_working" => queue_final_snapshot(Ok(snapshot_json(
            &ok_ws,
            &ok_panes,
            &serde_json::json!([{"terminal_id": "term-1", "pane_id": "pane-1", "agent": "codex", "agent_status": "working", "state_change_seq": 2, "completion_seq": null}]),
        ))),
        "detached_head" => {
            commands
                .branch_responses
                .borrow_mut()
                .extend(["issue-1-workflow".to_owned(), String::new()]);
        }
        "wrong_branch" => {
            commands
                .branch_responses
                .borrow_mut()
                .extend(["issue-1-workflow".to_owned(), "main".to_owned()]);
        }
        "wrong_origin" => {
            commands.origin_responses.borrow_mut().extend([
                "git@github.com:acme-corp/service.git".to_owned(),
                "git@github.com:acme-corp/service.git".to_owned(),
                "git@github.com:acme-corp/other.git".to_owned(),
            ]);
        }
        _ => {
            commands.pr_head_responses.borrow_mut().extend([
                head_a.to_owned(),
                head_a.to_owned(),
                head_b,
            ]);
        }
    }
}

#[test]
fn unverifiable_terminal_checkout_or_late_remote_change_defers_or_rejects_reused_ci_fix()
-> TestResult {
    for mode in [
        "git_error",
        "invalid_sha",
        "empty_sha",
        "snapshot_error",
        "missing_checkout_path",
        "relative_checkout_path",
        "ambiguous_pane",
        "mismatched_pane_id",
        "terminal_became_working",
        "detached_head",
        "wrong_branch",
        "wrong_origin",
        "late_remote_head_changed",
    ] {
        let mut h = Harness::new(true)?;
        let dispatcher = WorkflowDispatcher {
            config: h.config()?,
            commands: Commands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        *dispatcher.commands.checkout_path.borrow_mut() =
            Some("/tmp/worktrees/service/issue-1-workflow".to_owned());
        configure_unverifiable_mode(&dispatcher.commands, mode);
        let lock = h.lock()?;
        let result = dispatcher.dispatch_planned(
            &lock,
            &mut h.state,
            &h.batch,
            &[h.candidate.clone()],
            &h.policy,
        );
        if mode == "late_remote_head_changed" {
            let err = result.err().ok_or("expected remote head error")?;
            assert!(
                err.to_string()
                    .contains("PR head changed before prompt submission"),
                "{mode}: {err}"
            );
        } else {
            assert_eq!(result?.0, WakeupOutcome::Skipped, "{mode}");
        }
        assert!(h.state.planning().ci_attempts.is_empty(), "{mode}");
        assert!(h.state.planning().ci_failures.is_empty(), "{mode}");
        assert!(
            !dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt")),
            "{mode}"
        );
    }
    Ok(())
}

#[test]
fn already_open_session_with_mismatched_local_head_parks_without_consuming_ci_attempt() -> TestResult
{
    let mut h = Harness::new(true)?;
    configure_fix_ci_workflow(&h.root)?;
    h.config()?.configure_policy(&mut h.policy)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    *dispatcher.commands.checkout_path.borrow_mut() =
        Some("/tmp/worktrees/service/issue-1-workflow".to_owned());
    *dispatcher.commands.local_head.borrow_mut() = Ok("b".repeat(40));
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
    let failing = run_tests::Source(pr_adapter_with_head(
        &initial_adapter,
        dispatch_support::SHA,
        "10",
        "completed",
        Some("failure"),
    )?);
    let parked = agent_supervisor_runtime::run::run_pass_with_planning(
        &h.store,
        agent_supervisor_domain::Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&failing],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(parked.counters.wakeups, 0);
    assert!(parked.sent_decisions.is_empty() && parked.pending_decisions.is_empty());
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .all(|(_, args)| args.get(1).is_none_or(|arg| arg != "prompt"))
    );
    let state_after_park = h.store.load_state()?.ok_or("state")?;
    assert!(state_after_park.planning().ci_attempts.is_empty());
    assert!(state_after_park.planning().ci_failures.is_empty());
    let decision = state_after_park
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "ci_failure")
        .ok_or("parked ci_failure decision")?;
    assert_eq!(
        decision.status(),
        agent_supervisor_store::store::DecisionStatus::AwaitingHuman
    );
    let reason = decision
        .transitions()
        .last()
        .and_then(|transition| transition.reason())
        .map(agent_supervisor_domain::NonEmptyText::as_str)
        .ok_or("park reason")?;
    assert!(reason.contains("unaligned PR checkout"), "{reason}");

    let next_pass = agent_supervisor_runtime::run::run_pass_with_planning(
        &h.store,
        agent_supervisor_domain::Timestamp::parse("2026-12-15T14:04:00Z")?,
        &dispatcher.commands,
        &[&failing],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(next_pass.sent_decisions.is_empty() && next_pass.pending_decisions.is_empty());
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .all(|(_, args)| args.get(1).is_none_or(|arg| arg != "prompt"))
    );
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
        *dispatcher.commands.local_head.borrow_mut() = Ok(head.clone());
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
        root.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement", "tdd"]
[defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready", "resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
next = {{pr_opened = "wait"}}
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
next = {{ci_failed = "fix_ci"}}
[contexts.work]
bots = ["work-bot"]
[contexts.work.repositories."{}"]
forge = "github"
"#,
            crate::dispatch::dispatch_support::REPO
        ),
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
        *dispatcher.commands.local_head.borrow_mut() = Ok(head.clone());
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
        assert!(notifications.borrow().is_empty());
        assert_eq!(escalated.counters.wakeups, 0);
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
        let body = fs::read_to_string(h.root.join("config.toml"))?.replace(
            "action = \"agent\"\nprompt = \"prompts/fix_ci.md\"",
            "action = \"human\"",
        );
        fs::write(h.root.join("config.toml"), body)?;
    } else if mode == "max_visits_reached" {
        let body = fs::read_to_string(h.root.join("config.toml"))?.replace(
            "[workflows.ticket.steps.fix_ci]",
            "[workflows.ticket.steps.fix_ci]\nmax_visits = 1",
        );
        fs::write(h.root.join("config.toml"), body)?;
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
                completion: None,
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
fn pending_ci_intervention_without_an_agent_question_never_wakes() -> TestResult {
    for (mode, expect_webhook) in [
        ("local_code_fix_available", false),
        ("local_fix_with_active_execution", false),
        ("pending_local_ci_failure_same_pr", false),
        ("infrastructure_outage", false),
        ("unknown_failure", false),
        ("retry_limit_reached", false),
        ("max_visits_reached", false),
        ("no_local_ci_failed_agent_step", false),
        ("observe_only_repo", false),
    ] {
        assert_intervention_escalation_mode(mode, expect_webhook)?;
    }
    Ok(())
}

fn assert_github_actions_log_case(mode: &str, log_result: Result<String, String>) -> TestResult {
    let mut h = Harness::new(true)?;
    configure_fix_ci_workflow(&h.root)?;
    h.config()?.configure_policy(&mut h.policy)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    "Process exited with code 1".clone_into(&mut dispatcher.commands.evidence.borrow_mut());
    *dispatcher.commands.check_details_url.borrow_mut() =
        Some("https://github.com/acme-corp/service/actions/runs/42/job/99".to_owned());
    *dispatcher.commands.failed_job_logs.borrow_mut() = Some(log_result);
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
    let failing = run_tests::Source(pr_adapter_with_head(
        &initial_adapter,
        dispatch_support::SHA,
        "10",
        "completed",
        Some("failure"),
    )?);
    let outcome = agent_supervisor_runtime::run::run_pass_with_planning(
        &h.store,
        agent_supervisor_domain::Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&failing],
        &Quota,
        &dispatcher,
        &policies,
    );
    let expected_args = [
        "run",
        "view",
        "--repo",
        dispatch_support::REPO,
        "--job",
        "99",
        "--log-failed",
    ];
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(prog, args)| prog == "gh" && args == &expected_args),
        "{mode}: expected gh run view --log-failed call"
    );
    assert_gh_log_outcome(mode, outcome, &h, &dispatcher, &failing, &policies)
}

fn assert_gh_log_outcome(
    mode: &str,
    outcome: Result<
        agent_supervisor_runtime::run::RunReport,
        agent_supervisor_runtime::run::RunError,
    >,
    h: &Harness,
    dispatcher: &WorkflowDispatcher<Commands>,
    failing: &run_tests::Source,
    policies: &agent_supervisor_runtime::run::RunPolicies,
) -> TestResult {
    match mode {
        "in_progress_run" => {
            let report = outcome?;
            assert!(report.sent_decisions.is_empty(), "{mode}");
            assert!(report.partial_errors.is_empty(), "{mode}");
            let follow_up = agent_supervisor_runtime::run::run_pass_with_planning(
                &h.store,
                agent_supervisor_domain::Timestamp::parse("2026-12-15T14:04:00Z")?,
                &dispatcher.commands,
                &[failing],
                &Quota,
                dispatcher,
                policies,
            )?;
            assert!(follow_up.sent_decisions.is_empty(), "{mode} follow-up");
            let prompted = dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"));
            assert!(!prompted, "{mode}");
        }
        "completed_job_logs" => assert_eq!(outcome?.sent_decisions.len(), 1, "{mode}"),
        _ => {
            let report = outcome?;
            assert!(report.sent_decisions.is_empty(), "{mode}");
            let diag = report
                .partial_errors
                .iter()
                .find(|err| {
                    err.code().map(agent_supervisor_domain::ErrorCode::as_str)
                        == Some("ci_log_unavailable")
                })
                .ok_or("expected ci_log_unavailable diagnostic for gh HTTP 500")?;
            assert!(
                diag.message().as_str().contains("view_failed_check_logs")
                    && diag.message().as_str().contains("HTTP 500"),
                "{mode}: {}",
                diag.message()
            );
            let prompted = dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"));
            assert!(!prompted, "{mode}");
        }
    }
    Ok(())
}

#[test]
fn github_actions_failed_job_logs_skip_in_progress_runs_use_completed_logs_and_record_other_errors()
-> TestResult {
    for (mode, log_result) in [
        (
            "in_progress_run",
            Err(
                "gh rejected operation: run 42 is still in progress; logs will be available when it is complete\n"
                    .to_owned(),
            ),
        ),
        (
            "completed_job_logs",
            Ok("error[E0308]: mismatched types\n".to_owned()),
        ),
        (
            "other_gh_error",
            Err("gh rejected operation: HTTP 500: Internal Server Error".to_owned()),
        ),
    ] {
        assert_github_actions_log_case(mode, log_result)?;
    }
    Ok(())
}
