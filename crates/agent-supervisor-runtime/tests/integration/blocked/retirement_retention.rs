use agent_supervisor_runtime::inspection::read_snapshot_at;
use agent_supervisor_store::store::{DecisionId, DecisionRecord, MachineState};

use super::helpers::{agent_for_repo, observe_policies, run_planning_pass, save_state};
use super::retirement_helpers::{
    ACTIVE_STATUSES, SeedBlockedCase, insert_herdr_blocked_decision, seed_active_blocked_decision,
};
use super::*;

#[test]
fn still_blocked_in_scope_terminal_keeps_sent_claimed_and_awaiting_human_decisions_unchanged()
-> Result<(), Box<dyn Error>> {
    let case = SeedBlockedCase {
        id_raw: "declared_blocked-still-blocked",
        terminal_id: "term_still_blocked",
        workspace_id: "w1",
        pane_id: "w1:p1",
        empty_status: AgentStatus::Blocked,
        state_change_seq: 7,
        repository: Some("acme/service"),
        baseline_repos: &["acme/service"],
    };
    let t0 = ts("2026-12-23T10:00:00Z")?;
    let t1 = ts("2026-12-23T10:05:00Z")?;
    let policies = observe_policies(&["acme/service"])?;
    let blocked_agent = agent_for_repo(
        "term_still_blocked",
        "w1",
        "w1:p1",
        AgentStatus::Blocked,
        7,
        Some("acme/service"),
    )?;

    for target_status in ACTIVE_STATUSES {
        for empty_blocked_state in [false, true] {
            let tmp = TempRoot::new("blocked", "keep-still-blocked")?;
            let store = tmp.store(RunMode::Live);
            let decision_id = seed_active_blocked_decision(
                &store,
                &t0,
                &case,
                target_status,
                empty_blocked_state,
            )?;

            let dispatcher = RecordingDispatcher::accepting();
            let report = run_planning_pass(
                &store,
                t1.clone(),
                &StaticHerdr::from_snapshot(herdr_snapshot(vec![blocked_agent.clone()])?),
                &policies,
                &dispatcher,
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
    let tmp = TempRoot::new("blocked", "issue-212-status")?;
    let store = tmp.store(RunMode::Live);
    let t0 = ts("2026-12-23T10:00:00Z")?;
    let t1 = ts("2026-12-24T10:00:00Z")?;
    let (stale_ids, active_blocked_id) = seed_issue_212_state(&store, &t0)?;

    let before = read_snapshot_at(&store, Some(t1.as_str()))?;
    assert_eq!(
        before.status.pointer("/counters/decisions/awaiting_human"),
        Some(&json!(4))
    );

    let herdr = StaticHerdr::from_snapshot(herdr_snapshot(vec![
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
    let policies = observe_policies(&["acme/service"])?;
    let report = run_planning_pass(
        &store,
        t1.clone(),
        &herdr,
        &policies,
        &DisabledWakeupDispatcher,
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
