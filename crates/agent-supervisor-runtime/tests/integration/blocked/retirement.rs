use super::*;
use std::num::NonZeroU64;

use agent_supervisor_domain::EventId;
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::inspection::read_snapshot_at;
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_runtime::run::{RunPolicies, read_blocked_state, run_pass_with_planning};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunLockAcquisition,
};

fn agent_for_repo(
    terminal_id: &str,
    workspace_id: &str,
    pane_id: &str,
    status: AgentStatus,
    state_change_seq: u64,
    repository: Option<&str>,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:t1"))?,
        pane_id: HerdrId::parse(pane_id)?,
        agent: Some(NonEmptyText::parse("codex")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq,
        completion_seq: None,
        issue_key: None,
        repository: repository.map(RepositoryId::parse).transpose()?,
    }))
}

fn observe_repo_policies(repos: &[&str]) -> Result<RunPolicies, Box<dyn Error>> {
    let mut planning = PlanPolicy::default();
    for repo in repos {
        planning.repositories.insert(
            RepositoryId::parse(*repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Observe,
                user: None,
                active_cap: None,
            },
        );
    }
    Ok(RunPolicies {
        planning,
        ..RunPolicies::default()
    })
}

fn save_state(store: &StateStore, state: &MachineState) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(state)?;
    lock.release()?;
    Ok(())
}

fn transition_decision(
    state: &mut MachineState,
    id: &DecisionId,
    target: DecisionStatus,
    at: &Timestamp,
) -> Result<(), Box<dyn Error>> {
    match target {
        DecisionStatus::Pending => {}
        DecisionStatus::Sent => {
            state.mark_decision_sent(id, at.clone())?;
        }
        DecisionStatus::Claimed => {
            state.mark_decision_sent(id, at.clone())?;
            let claim = NonZeroU64::new(1).ok_or("claim number")?;
            state.mark_decision_claimed(id, claim, at.clone())?;
        }
        DecisionStatus::AwaitingHuman => {
            state.mark_decision_sent(id, at.clone())?;
            state.await_decision_human(
                id,
                at.clone(),
                NonEmptyText::parse("Webhook delivery limit reached; awaiting human input")?,
            )?;
        }
        DecisionStatus::Handled | DecisionStatus::Obsolete => {
            return Err("unexpected terminal target status".into());
        }
    }
    Ok(())
}

fn insert_herdr_blocked_decision(
    state: &mut MachineState,
    id_raw: &str,
    terminal_id: &str,
    status: AgentStatus,
    state_change_seq: u64,
    target_status: DecisionStatus,
    at: &Timestamp,
) -> Result<DecisionId, Box<dyn Error>> {
    let id = DecisionId::parse(id_raw)?;
    let event = EventId::Herdr {
        terminal_id: HerdrId::parse(terminal_id)?,
        status,
        state_change_seq,
    };
    let record = DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse(KIND_DECLARED_BLOCKED)?,
        vec![event],
        NonEmptyText::parse(format!(
            "Herdr reports work item `herdr:{terminal_id}` blocked; human input is required"
        ))?,
        at.clone(),
    )?;
    state.insert_pending_decision(record)?;
    transition_decision(state, &id, target_status, at)?;
    Ok(id)
}

#[test]
fn vanished_terminal_retires_sent_claimed_and_awaiting_human_herdr_blocked_decisions()
-> Result<(), Box<dyn Error>> {
    let statuses = [
        DecisionStatus::Sent,
        DecisionStatus::Claimed,
        DecisionStatus::AwaitingHuman,
    ];
    for target_status in statuses {
        for empty_blocked_state in [false, true] {
            let tmp = TempDir::new("retire-vanished")?;
            let store = StateStore::new(tmp.path(), RunMode::Live);
            let t0 = ts("2026-12-23T10:00:00Z")?;
            let t1 = ts("2026-12-23T10:05:00Z")?;
            let policies = observe_repo_policies(&["acme/service"])?;

            let decision_id = if empty_blocked_state {
                let mut state = MachineState::empty(RunMode::Live, t0.clone());
                let id = insert_herdr_blocked_decision(
                    &mut state,
                    "declared_blocked-vanished",
                    "term_gone",
                    AgentStatus::Blocked,
                    5,
                    target_status,
                    &t0,
                )?;
                save_state(&store, &state)?;
                id
            } else {
                let agent = agent_for_repo(
                    "term_gone",
                    "w1",
                    "w1:p1",
                    AgentStatus::Blocked,
                    5,
                    Some("acme/service"),
                )?;
                let baseline = run_pass_with_planning(
                    &store,
                    t0.clone(),
                    &StubHerdr::new(herdr_snapshot(vec![agent])?),
                    &[&StubAdapter::new(adapter_result(
                        t0.clone(),
                        vec![],
                        vec![],
                    )?)],
                    &StubCodexbar::codex_eligible(),
                    &DisabledWakeupDispatcher,
                    &policies,
                )?;
                let id = baseline
                    .created_decisions
                    .first()
                    .ok_or("expected blocked decision")?
                    .clone();
                let mut state = store.load_state()?.ok_or("state")?;
                transition_decision(&mut state, &id, target_status, &t0)?;
                save_state(&store, &state)?;
                id
            };

            let report = run_pass_with_planning(
                &store,
                t1.clone(),
                &StubHerdr::new(herdr_snapshot(vec![])?),
                &[&StubAdapter::new(adapter_result(t1, vec![], vec![])?)],
                &StubCodexbar::codex_eligible(),
                &DisabledWakeupDispatcher,
                &policies,
            )?;

            assert_eq!(
                report.obsoleted_decisions,
                vec![decision_id.clone()],
                "status={target_status} empty_blocked_state={empty_blocked_state}"
            );
            assert_eq!(report.counters.decisions_created, 0);
            let persisted = store.load_state()?.ok_or("state")?;
            assert!(persisted.active_decision(&decision_id).is_none());
            assert_eq!(
                persisted
                    .historical_decision(&decision_id)
                    .map(DecisionRecord::status),
                Some(DecisionStatus::Obsolete)
            );
        }
    }
    Ok(())
}

#[test]
fn out_of_scope_terminal_retires_sent_claimed_and_awaiting_human_herdr_blocked_decisions()
-> Result<(), Box<dyn Error>> {
    let statuses = [
        DecisionStatus::Sent,
        DecisionStatus::Claimed,
        DecisionStatus::AwaitingHuman,
    ];
    for target_status in statuses {
        for empty_blocked_state in [false, true] {
            let tmp = TempDir::new("retire-out-of-scope")?;
            let store = StateStore::new(tmp.path(), RunMode::Live);
            let t0 = ts("2026-12-23T10:00:00Z")?;
            let t1 = ts("2026-12-23T10:05:00Z")?;
            let outside_agent = agent_for_repo(
                "term_outside",
                "w2",
                "w2:p1",
                AgentStatus::Idle,
                9,
                Some("other/repo"),
            )?;

            let decision_id = if empty_blocked_state {
                let mut state = MachineState::empty(RunMode::Live, t0.clone());
                let id = insert_herdr_blocked_decision(
                    &mut state,
                    "declared_blocked-outside",
                    "term_outside",
                    AgentStatus::Idle,
                    9,
                    target_status,
                    &t0,
                )?;
                save_state(&store, &state)?;
                id
            } else {
                let blocked_outside = agent_for_repo(
                    "term_outside",
                    "w2",
                    "w2:p1",
                    AgentStatus::Blocked,
                    9,
                    Some("other/repo"),
                )?;
                let wide_policies = observe_repo_policies(&["acme/service", "other/repo"])?;
                let baseline = run_pass_with_planning(
                    &store,
                    t0.clone(),
                    &StubHerdr::new(herdr_snapshot(vec![blocked_outside])?),
                    &[&StubAdapter::new(adapter_result(
                        t0.clone(),
                        vec![],
                        vec![],
                    )?)],
                    &StubCodexbar::codex_eligible(),
                    &DisabledWakeupDispatcher,
                    &wide_policies,
                )?;
                let id = baseline
                    .created_decisions
                    .first()
                    .ok_or("expected blocked decision")?
                    .clone();
                let mut state = store.load_state()?.ok_or("state")?;
                transition_decision(&mut state, &id, target_status, &t0)?;
                save_state(&store, &state)?;
                id
            };

            let scoped_policies = observe_repo_policies(&["acme/service"])?;
            let report = run_pass_with_planning(
                &store,
                t1.clone(),
                &StubHerdr::new(herdr_snapshot(vec![outside_agent])?),
                &[&StubAdapter::new(adapter_result(t1, vec![], vec![])?)],
                &StubCodexbar::codex_eligible(),
                &DisabledWakeupDispatcher,
                &scoped_policies,
            )?;

            assert_eq!(
                report.obsoleted_decisions,
                vec![decision_id.clone()],
                "status={target_status} empty_blocked_state={empty_blocked_state}"
            );
            assert_eq!(report.counters.decisions_created, 0);
            let persisted = store.load_state()?.ok_or("state")?;
            assert!(persisted.active_decision(&decision_id).is_none());
            assert_eq!(
                persisted
                    .historical_decision(&decision_id)
                    .map(DecisionRecord::status),
                Some(DecisionStatus::Obsolete)
            );
        }
    }
    Ok(())
}

#[test]
fn progress_retires_sent_claimed_and_awaiting_human_herdr_blocked_decisions()
-> Result<(), Box<dyn Error>> {
    let statuses = [
        DecisionStatus::Sent,
        DecisionStatus::Claimed,
        DecisionStatus::AwaitingHuman,
    ];
    for target_status in statuses {
        let tmp = TempDir::new("retire-progress")?;
        let store = StateStore::new(tmp.path(), RunMode::Live);
        let t0 = ts("2026-12-23T10:00:00Z")?;
        let t1 = ts("2026-12-23T10:05:00Z")?;
        let policies = observe_repo_policies(&["acme/service"])?;

        let blocked_agent = agent_for_repo(
            "term_progress",
            "w1",
            "w1:p1",
            AgentStatus::Blocked,
            5,
            Some("acme/service"),
        )?;
        let baseline = run_pass_with_planning(
            &store,
            t0.clone(),
            &StubHerdr::new(herdr_snapshot(vec![blocked_agent])?),
            &[&StubAdapter::new(adapter_result(
                t0.clone(),
                vec![],
                vec![],
            )?)],
            &StubCodexbar::codex_eligible(),
            &DisabledWakeupDispatcher,
            &policies,
        )?;
        let decision_id = baseline
            .created_decisions
            .first()
            .ok_or("expected blocked decision")?
            .clone();
        let mut state = store.load_state()?.ok_or("state")?;
        transition_decision(&mut state, &decision_id, target_status, &t0)?;
        save_state(&store, &state)?;

        let working_agent = agent_for_repo(
            "term_progress",
            "w1",
            "w1:p1",
            AgentStatus::Working,
            6,
            Some("acme/service"),
        )?;
        let report = run_pass_with_planning(
            &store,
            t1.clone(),
            &StubHerdr::new(herdr_snapshot(vec![working_agent])?),
            &[&StubAdapter::new(adapter_result(t1, vec![], vec![])?)],
            &StubCodexbar::codex_eligible(),
            &DisabledWakeupDispatcher,
            &policies,
        )?;
        assert_eq!(
            report.obsoleted_decisions,
            vec![decision_id.clone()],
            "progress status={target_status}"
        );
        let persisted = store.load_state()?.ok_or("state")?;
        assert_eq!(
            persisted
                .historical_decision(&decision_id)
                .map(DecisionRecord::status),
            Some(DecisionStatus::Obsolete)
        );
    }
    Ok(())
}

#[test]
fn untracked_work_retires_awaiting_human_herdr_blocked_decision() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("retire-untracked-idle")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let t0 = ts("2026-12-23T10:00:00Z")?;
    let t1 = ts("2026-12-23T10:05:00Z")?;
    let policies = observe_repo_policies(&["acme/service"])?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let untracked_id = insert_herdr_blocked_decision(
        &mut state,
        "declared_blocked-untracked",
        "term_idle_in_scope",
        AgentStatus::Idle,
        4,
        DecisionStatus::AwaitingHuman,
        &t0,
    )?;
    save_state(&store, &state)?;

    let idle_in_scope = agent_for_repo(
        "term_idle_in_scope",
        "w1",
        "w1:p1",
        AgentStatus::Idle,
        4,
        Some("acme/service"),
    )?;
    let report = run_pass_with_planning(
        &store,
        t1.clone(),
        &StubHerdr::new(herdr_snapshot(vec![idle_in_scope])?),
        &[&StubAdapter::new(adapter_result(t1, vec![], vec![])?)],
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    assert_eq!(report.obsoleted_decisions, vec![untracked_id.clone()]);
    assert_eq!(report.counters.decisions_created, 0);
    let persisted = store.load_state()?.ok_or("state")?;
    assert_eq!(
        persisted
            .historical_decision(&untracked_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn still_blocked_in_scope_terminal_keeps_sent_claimed_and_awaiting_human_decisions_unchanged()
-> Result<(), Box<dyn Error>> {
    let statuses = [
        DecisionStatus::Sent,
        DecisionStatus::Claimed,
        DecisionStatus::AwaitingHuman,
    ];
    for target_status in statuses {
        for empty_blocked_state in [false, true] {
            let tmp = TempDir::new("keep-still-blocked")?;
            let store = StateStore::new(tmp.path(), RunMode::Live);
            let t0 = ts("2026-12-23T10:00:00Z")?;
            let t1 = ts("2026-12-23T10:05:00Z")?;
            let policies = observe_repo_policies(&["acme/service"])?;
            let blocked_agent = agent_for_repo(
                "term_still_blocked",
                "w1",
                "w1:p1",
                AgentStatus::Blocked,
                7,
                Some("acme/service"),
            )?;

            let decision_id = if empty_blocked_state {
                let mut state = MachineState::empty(RunMode::Live, t0.clone());
                let id = insert_herdr_blocked_decision(
                    &mut state,
                    "declared_blocked-still-blocked",
                    "term_still_blocked",
                    AgentStatus::Blocked,
                    7,
                    target_status,
                    &t0,
                )?;
                save_state(&store, &state)?;
                id
            } else {
                let baseline = run_pass_with_planning(
                    &store,
                    t0.clone(),
                    &StubHerdr::new(herdr_snapshot(vec![blocked_agent.clone()])?),
                    &[&StubAdapter::new(adapter_result(
                        t0.clone(),
                        vec![],
                        vec![],
                    )?)],
                    &StubCodexbar::codex_eligible(),
                    &DisabledWakeupDispatcher,
                    &policies,
                )?;
                let id = baseline
                    .created_decisions
                    .first()
                    .ok_or("expected blocked decision")?
                    .clone();
                let mut state = store.load_state()?.ok_or("state")?;
                transition_decision(&mut state, &id, target_status, &t0)?;
                save_state(&store, &state)?;
                id
            };

            let dispatcher = RecordingDispatcher::accepting();
            let report = run_pass_with_planning(
                &store,
                t1.clone(),
                &StubHerdr::new(herdr_snapshot(vec![blocked_agent])?),
                &[&StubAdapter::new(adapter_result(t1, vec![], vec![])?)],
                &StubCodexbar::codex_eligible(),
                &dispatcher,
                &policies,
            )?;

            assert!(
                report.obsoleted_decisions.is_empty(),
                "status={target_status} empty_blocked_state={empty_blocked_state}"
            );
            assert_eq!(report.counters.decisions_created, 0);
            assert_eq!(report.counters.wakeups, 0);
            assert!(dispatcher.batches().is_empty());
            let persisted = store.load_state()?.ok_or("state")?;
            assert_eq!(
                persisted
                    .active_decision(&decision_id)
                    .map(DecisionRecord::status),
                Some(target_status)
            );
            let blocked = read_blocked_state(store.paths())?.ok_or("expected blocked.json")?;
            let key: WorkKey = "herdr:term_still_blocked".parse()?;
            assert_eq!(
                blocked
                    .works()
                    .get(&key)
                    .and_then(|tracked| tracked.declared_decision_id.as_ref()),
                Some(&decision_id)
            );
        }
    }
    Ok(())
}

fn seed_issue_212_state(
    store: &StateStore,
    t0: &Timestamp,
) -> Result<(Vec<DecisionId>, DecisionId), Box<dyn Error>> {
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let mut stale_ids = Vec::new();
    for (id_raw, terminal, status, seq) in [
        (
            "declared_blocked-vanished-1",
            "term_vanished",
            AgentStatus::Blocked,
            3,
        ),
        (
            "declared_blocked-outside-1",
            "term_other_1",
            AgentStatus::Idle,
            11,
        ),
        (
            "declared_blocked-outside-2",
            "term_other_2",
            AgentStatus::Idle,
            12,
        ),
    ] {
        stale_ids.push(insert_herdr_blocked_decision(
            &mut state,
            id_raw,
            terminal,
            status,
            seq,
            DecisionStatus::AwaitingHuman,
            t0,
        )?);
    }
    let active_blocked_id = insert_herdr_blocked_decision(
        &mut state,
        "declared_blocked-active-in-scope",
        "term_in_scope",
        AgentStatus::Blocked,
        20,
        DecisionStatus::AwaitingHuman,
        t0,
    )?;
    save_state(store, &state)?;
    Ok((stale_ids, active_blocked_id))
}

#[test]
fn inspection_status_json_no_longer_counts_retired_stale_herdr_decisions_as_awaiting_human()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("issue-212-status")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let t0 = ts("2026-12-23T10:00:00Z")?;
    let t1 = ts("2026-12-24T10:00:00Z")?;
    let (stale_ids, active_blocked_id) = seed_issue_212_state(&store, &t0)?;

    let before = read_snapshot_at(&store, Some(t1.as_str()))?;
    assert_eq!(
        before.status.pointer("/counters/decisions/awaiting_human"),
        Some(&json!(4))
    );

    let herdr = StubHerdr::new(herdr_snapshot(vec![
        agent_for_repo(
            "term_other_1",
            "w2",
            "w2:p1",
            AgentStatus::Idle,
            11,
            Some("outside/repo"),
        )?,
        agent_for_repo(
            "term_other_2",
            "w3",
            "w3:p1",
            AgentStatus::Idle,
            12,
            Some("outside/repo"),
        )?,
        agent_for_repo(
            "term_in_scope",
            "w4",
            "w4:p1",
            AgentStatus::Blocked,
            20,
            Some("acme/service"),
        )?,
    ])?);
    let policies = observe_repo_policies(&["acme/service"])?;
    let report = run_pass_with_planning(
        &store,
        t1.clone(),
        &herdr,
        &[&StubAdapter::new(adapter_result(
            t1.clone(),
            vec![],
            vec![],
        )?)],
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    assert_eq!(report.counters.decisions_obsoleted, 3);
    assert_eq!(report.counters.decisions_created, 0);
    for id in &stale_ids {
        assert!(report.obsoleted_decisions.contains(id));
    }

    let after = read_snapshot_at(&store, Some(t1.as_str()))?;
    assert_eq!(
        after.status.pointer("/counters/decisions/awaiting_human"),
        Some(&json!(1))
    );
    assert_eq!(
        after.status.pointer("/counters/decisions/obsolete"),
        Some(&json!(3))
    );
    let persisted = store.load_state()?.ok_or("state")?;
    assert_eq!(
        persisted
            .active_decision(&active_blocked_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::AwaitingHuman)
    );
    Ok(())
}
