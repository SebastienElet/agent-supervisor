use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_planning::Reason;
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, MachineState, RunMode,
};
use serde_json::{Value, json};

use super::*;

#[test]
fn dispatch_starts_all_three_eligible_agents_within_active_capacity() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_multi_start_caps(&mut h, 3)?;

    let source = Source(four_issue_adapter(&h)?);
    let dispatcher = dispatcher_with(h.config()?, MultiAgentCommands::default());
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    let report = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(report.sent_decisions.len(), 3);
    assert_eq!(report.counters.wakeups, 1);
    assert_eq!(dispatcher.commands.start_count(), 3);
    assert_eq!(dispatcher.commands.prompt_count(), 3);
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.selected().count(), 3);
    assert_eq!(
        plan.items
            .iter()
            .filter(|item| item.reason == Reason::ActiveCapacity)
            .count(),
        1
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .planning()
            .executions
            .values()
            .filter(|execution| execution.verified)
            .count(),
        3
    );
    for session in &dispatcher.commands.state.borrow().sessions {
        let launch = state
            .planning()
            .session_cleanups
            .get(&session.terminal_id)
            .and_then(|record| record.launch.as_ref())
            .ok_or("missing workspace provenance")?;
        assert_eq!(launch.workspace.as_str(), session.workspace_id);
        assert_eq!(launch.root_pane.as_str(), session.pane_id);
        assert_eq!(launch.branch, session.branch);
    }
    Ok(())
}

#[test]
fn recent_wakeup_allows_multiple_ticket_starts_without_restarting_active_or_limited_tickets()
-> TestResult {
    start_other_tickets("2026-12-15T14:02:00Z")
}

#[test]
fn a_ticket_at_its_start_limit_does_not_reserve_another_tickets_slot() -> TestResult {
    start_other_tickets("2026-12-15T14:12:00Z")
}

fn start_other_tickets(at: &str) -> TestResult {
    let mut h = Harness::new(false)?;
    h.policy.caps.active_agents = 3;
    h.policy.caps.active_per_repo = 3;
    h.policy.caps.open_tasks = 6;
    let mut adapter = serde_json::to_value(four_issue_adapter(&h)?)?;
    *adapter
        .pointer_mut("/tickets/1/scheduling/priority")
        .ok_or("priority")? = json!("P0");
    let source = Source(serde_json::from_value(adapter)?);
    let queued_at = now()?;
    let mut state = MachineState::empty(RunMode::Live, queued_at.clone());
    state.upsert_adapter(source.0.clone());
    for (index, ticket) in source.0.tickets().iter().enumerate().skip(1) {
        let attempts = if index == 1 { 3 } else { 1 };
        for attempt in 0..attempts {
            let id = DecisionId::parse(format!("start-{index}-{attempt}"))?;
            state.insert_pending_decision(DecisionRecord::new_pending(
                id.clone(),
                DecisionKind::parse("issue_start")?,
                vec![ticket.event_id()],
                NonEmptyText::parse("Start ticket")?,
                queued_at.clone(),
            )?)?;
            if index == 1 {
                state.mark_decision_sent_via(&id, queued_at.clone(), DeliveryChannel::Direct)?;
                state.mark_direct_decision_completed(
                    &id,
                    queued_at.clone(),
                    NonEmptyText::parse("Session ended")?,
                )?;
            }
        }
    }
    let lock = h.lock()?;
    lock.save_state(&state)?;
    lock.release()?;
    let dispatcher = dispatcher_with(h.config()?, MultiAgentCommands::default());
    dispatcher
        .commands
        .state
        .borrow_mut()
        .sessions
        .push(MultiSession {
            workspace_id: "existing-workspace".to_owned(),
            terminal_id: "existing-terminal".to_owned(),
            pane_id: "existing-pane".to_owned(),
            repo: REPO.to_owned(),
            branch: "issue-1-workflow".to_owned(),
            checkout_path: h.root.join("existing-checkout").display().to_string(),
            agent: Some("codex".to_owned()),
            status: "working".to_owned(),
            seq: 1,
            completion_seq: None,
        });
    let policies = RunPolicies {
        wakeup: h.policy.wakeup.with_max_wakeups_per_hour(12)?,
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse(at)?,
        &dispatcher.commands,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(
        report.wakeup_deferral.is_none(),
        "{:?}",
        report.wakeup_deferral
    );
    assert!(report.created_decisions.is_empty());
    assert_eq!(
        report.sent_decisions,
        [
            DecisionId::parse("start-2-0")?,
            DecisionId::parse("start-3-0")?
        ]
    );
    assert_eq!(dispatcher.commands.start_count(), 2);
    assert_eq!(dispatcher.commands.prompt_count(), 2);
    assert_eq!(report.counters.wakeups, 1);
    Ok(())
}

#[test]
fn a_stopped_agent_with_unreadable_output_leaves_the_start_slot_for_another_ticket() -> TestResult {
    let mut h = Harness::new(false)?;
    let path = h.root.join("config.toml");
    let config = fs::read_to_string(&path)?;
    fs::write(
        &path,
        format!(
            r#"
{config}
[profiles.claude]
harness = "claude"
provider_pool = "claude"

[profiles.codex]
harness = "codex"
provider_pool = "codex"

[provider_pools.claude]
quota = "none"

[defaults.steps.ticket.start]
profiles = ["claude", "codex"]
"#
        ),
    )?;
    h.config()?.configure_policy(&mut h.policy)?;
    let mut adapter = serde_json::to_value(four_issue_adapter(&h)?)?;
    let tickets = adapter
        .get_mut("tickets")
        .and_then(Value::as_array_mut)
        .ok_or("tickets")?;
    tickets.truncate(2);
    *adapter
        .pointer_mut("/tickets/0/scheduling/priority")
        .ok_or("priority")? = json!("P0");
    let source = Source(serde_json::from_value(adapter)?);
    let dispatcher = dispatcher_with(h.config()?, MultiAgentCommands::default());
    dispatcher
        .commands
        .state
        .borrow_mut()
        .sessions
        .push(MultiSession {
            workspace_id: "existing-workspace".to_owned(),
            terminal_id: "existing-terminal".to_owned(),
            pane_id: "existing-pane".to_owned(),
            repo: REPO.to_owned(),
            branch: "issue-1-workflow".to_owned(),
            checkout_path: h.root.join("existing-checkout").display().to_string(),
            agent: Some("codex".to_owned()),
            status: "idle".to_owned(),
            seq: 2,
            completion_seq: Some(1),
        });
    for at in ["2026-12-15T14:00:00Z", "2026-12-15T14:02:00Z"] {
        let report = run_pass_at(
            &h,
            Timestamp::parse(at)?,
            &dispatcher.commands,
            &[&source],
            &dispatcher,
        )?;
        if at.ends_with("02:00Z") {
            let plan = report.plan.ok_or("plan")?;
            let stopped = plan
                .items
                .iter()
                .find(|item| item.candidate.work_id == format!("{REPO}#1"))
                .ok_or("stopped ticket")?;
            assert_eq!(stopped.reason, Reason::Blocked);
            assert!(stopped.skipped_profiles.is_empty());
            let selected = plan
                .items
                .iter()
                .find(|item| item.reason == Reason::Selected)
                .ok_or("selected ticket")?;
            assert_eq!(selected.candidate.work_id, format!("{REPO}#2"));
            assert_eq!(selected.provider_pool.as_deref(), Some("claude"));
            assert_eq!(report.sent_decisions.len(), 1);
        }
    }
    assert_eq!(dispatcher.commands.prompt_count(), 1);
    Ok(())
}

#[test]
fn direct_multi_start_preserves_verified_launch_when_later_candidate_fails_start() -> TestResult {
    let mut h = Harness::new(false)?;
    configure_multi_start_caps(&mut h, 3)?;
    let source = Source(four_issue_adapter(&h)?);
    let commands = MultiAgentCommands::default();
    commands.state.borrow_mut().fail_start_for_branch = Some("issue-2-workflow".to_owned());
    let dispatcher = dispatcher_with(h.config()?, commands);
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    let report = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert!(
        !report.partial_errors.is_empty(),
        "expected diagnostic for failed second candidate"
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        state
            .planning()
            .executions
            .get("acme-corp/service#1")
            .is_some_and(|execution| execution.verified),
        "first candidate verified execution must survive second candidate failure"
    );
    assert!(
        !state
            .planning()
            .executions
            .contains_key("acme-corp/service#2"),
        "failed unsubmitted second candidate must not persist an execution"
    );
    assert!(
        state
            .planning()
            .executions
            .get("acme-corp/service#3")
            .is_some_and(|execution| execution.verified),
        "third candidate must still start after second candidate fails"
    );
    assert!(!state.planning().retry_after.is_empty());
    assert_eq!(
        state
            .decisions()
            .iter()
            .filter(|decision| decision.status() == DecisionStatus::Sent)
            .count(),
        2
    );
    Ok(())
}
