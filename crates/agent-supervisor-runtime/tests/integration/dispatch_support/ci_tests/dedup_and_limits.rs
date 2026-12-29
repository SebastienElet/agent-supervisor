use agent_supervisor_domain::{CommitSha, EventId, ExternalId, NonEmptyText};
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};

use super::*;

#[test]
fn deduplicates_failure_per_pr_and_commit_and_caps_fixes_at_two_across_restart() -> TestResult {
    let mut h = Harness::new(true)?;
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Sent);
    *dispatcher.commands.status.borrow_mut() = "idle".to_owned();
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Skipped);
    let observed = initial_github_adapter(&h)?;
    for check in [11, 12] {
        let mut events = h
            .batch
            .decisions
            .first()
            .ok_or("decision")?
            .event_ids()
            .to_vec();
        for event in &mut events {
            if let EventId::CiRun { ci_id, .. } = event {
                *ci_id = ExternalId::parse(check.to_string())?;
            }
        }
        let decision = DecisionRecord::new_pending(
            DecisionId::parse(format!("fix-{check}"))?,
            DecisionKind::parse("ci_failure")?,
            events,
            NonEmptyText::parse("New failure")?,
            now()?,
        )?;
        h.batch.decisions = vec![decision.clone()];
        h.state = lock.load_state()?.ok_or("state")?;
        h.state.upsert_adapter(observed.clone());
        h.state.insert_pending_decision(decision)?;
        assert_eq!(
            h.dispatch_once(&lock, &dispatcher)?,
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
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    for (index, letter) in ['a', 'b', 'c'].into_iter().enumerate() {
        let head = letter.to_string().repeat(40);
        let mut adapter = serde_json::to_value(initial_github_adapter(&h)?)?;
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
            if let EventId::PullRequestHead { head_sha, .. } = event {
                *head_sha = CommitSha::parse(&head)?;
            }
        }
        let decision = DecisionRecord::new_pending(
            DecisionId::parse(format!("head-fix-{index}"))?,
            DecisionKind::parse("ci_failure")?,
            events,
            NonEmptyText::parse("Current-head failure")?,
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
        *dispatcher.commands.local_head.borrow_mut() = Ok(head);
        "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
        assert_eq!(
            h.dispatch_once(&lock, &dispatcher)?,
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
fn local_fix_ci_handles_code_failures_without_webhook_and_escalates_at_retry_limit() -> TestResult {
    let mut h = Harness::new(true)?;
    configure_fix_ci_workflow(&h.root)?;
    h.config()?.configure_policy(&mut h.policy)?;
    let (dispatcher, notifications) = recording_dispatcher(&h)?;
    let initial_adapter = initial_github_adapter(&h)?;
    run_in_progress_baseline(&h, &initial_adapter, &dispatcher)?;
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
        let source = StaticAdapter(pr_adapter_with_head(
            &initial_adapter,
            &head,
            check_id,
            "completed",
            Some("failure"),
        )?);
        let report = run_pass_at(
            &h,
            minute_ts(14, minute)?,
            &dispatcher.commands,
            &[&source],
            &dispatcher,
        )?;
        assert!(notifications.borrow().is_empty());
        if attempt < 2 {
            assert_eq!(report.sent_decisions.len(), 1);
            continue;
        }
        assert!(report.sent_decisions.is_empty());
        let escalated = run_pass_at(
            &h,
            minute_ts(14, 40)?,
            &dispatcher.commands,
            &[&source],
            &dispatcher,
        )?;
        assert!(notifications.borrow().is_empty());
        assert_eq!(escalated.counters.wakeups, 0);
    }
    assert_eq!(dispatcher.commands.prompt_count(), 2);
    Ok(())
}
