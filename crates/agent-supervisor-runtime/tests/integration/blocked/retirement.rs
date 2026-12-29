use agent_supervisor_store::store::MachineState;

use super::helpers::{agent_for_repo, observe_policies, run_planning_pass, save_state};
use super::retirement_helpers::{
    ACTIVE_STATUSES, SeedBlockedCase, assert_decision_retired, insert_herdr_blocked_decision,
    seed_active_blocked_decision,
};
use super::*;

fn assert_matrix_retires(
    label: &str,
    case: &SeedBlockedCase<'_>,
    followup_agents: &[AgentSnapshot],
    empty_modes: &[bool],
) -> Result<(), Box<dyn Error>> {
    let t0 = ts("2026-12-23T10:00:00Z")?;
    let t1 = ts("2026-12-23T10:05:00Z")?;
    let policies = observe_policies(&["acme/service"])?;

    for target_status in ACTIVE_STATUSES {
        for &empty_blocked_state in empty_modes {
            let tmp = TempRoot::new("blocked", label)?;
            let store = tmp.store(RunMode::Live);
            let decision_id = seed_active_blocked_decision(
                &store,
                &t0,
                case,
                target_status,
                empty_blocked_state,
            )?;
            let report = run_planning_pass(
                &store,
                t1.clone(),
                &StaticHerdr::from_snapshot(herdr_snapshot(followup_agents.to_vec())?),
                &policies,
                &DisabledWakeupDispatcher,
            )?;
            assert_decision_retired(
                &store,
                &report,
                &decision_id,
                &format!("status={target_status} empty_blocked_state={empty_blocked_state}"),
            )?;
        }
    }
    Ok(())
}

#[test]
fn vanished_terminal_retires_sent_claimed_and_awaiting_human_herdr_blocked_decisions()
-> Result<(), Box<dyn Error>> {
    let case = SeedBlockedCase {
        id_raw: "declared_blocked-vanished",
        terminal_id: "term_gone",
        workspace_id: "w1",
        pane_id: "w1:p1",
        empty_status: AgentStatus::Blocked,
        state_change_seq: 5,
        repository: Some("acme/service"),
        baseline_repos: &["acme/service"],
    };
    assert_matrix_retires("retire-vanished", &case, &[], &[false, true])
}

#[test]
fn out_of_scope_terminal_retires_sent_claimed_and_awaiting_human_herdr_blocked_decisions()
-> Result<(), Box<dyn Error>> {
    let case = SeedBlockedCase {
        id_raw: "declared_blocked-outside",
        terminal_id: "term_outside",
        workspace_id: "w2",
        pane_id: "w2:p1",
        empty_status: AgentStatus::Idle,
        state_change_seq: 9,
        repository: Some("other/repo"),
        baseline_repos: &["acme/service", "other/repo"],
    };
    let outside_agent = agent_for_repo(
        "term_outside",
        "w2",
        "w2:p1",
        AgentStatus::Idle,
        9,
        Some("other/repo"),
    )?;
    assert_matrix_retires(
        "retire-out-of-scope",
        &case,
        &[outside_agent],
        &[false, true],
    )
}

#[test]
fn progress_retires_sent_claimed_and_awaiting_human_herdr_blocked_decisions()
-> Result<(), Box<dyn Error>> {
    let case = SeedBlockedCase {
        id_raw: "declared_blocked-progress",
        terminal_id: "term_progress",
        workspace_id: "w1",
        pane_id: "w1:p1",
        empty_status: AgentStatus::Blocked,
        state_change_seq: 5,
        repository: Some("acme/service"),
        baseline_repos: &["acme/service"],
    };
    let working_agent = agent_for_repo(
        "term_progress",
        "w1",
        "w1:p1",
        AgentStatus::Working,
        6,
        Some("acme/service"),
    )?;
    assert_matrix_retires("retire-progress", &case, &[working_agent], &[false])
}

#[test]
fn untracked_work_retires_awaiting_human_herdr_blocked_decision() -> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "retire-untracked-idle")?;
    let store = tmp.store(RunMode::Live);
    let t0 = ts("2026-12-23T10:00:00Z")?;
    let t1 = ts("2026-12-23T10:05:00Z")?;
    let policies = observe_policies(&["acme/service"])?;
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
    let report = run_planning_pass(
        &store,
        t1,
        &StaticHerdr::from_snapshot(herdr_snapshot(vec![idle_in_scope])?),
        &policies,
        &DisabledWakeupDispatcher,
    )?;
    assert_decision_retired(&store, &report, &untracked_id, "untracked idle")
}
