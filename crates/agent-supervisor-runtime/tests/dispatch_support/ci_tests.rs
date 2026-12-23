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
