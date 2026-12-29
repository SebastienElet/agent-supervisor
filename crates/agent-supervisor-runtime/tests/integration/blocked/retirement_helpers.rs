use std::{error::Error, num::NonZeroU64};

use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};
use agent_supervisor_process::herdr::{AgentStatus, HerdrId};
use agent_supervisor_runtime::run::{DisabledWakeupDispatcher, KIND_DECLARED_BLOCKED, RunReport};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunMode, StateStore,
};

use crate::runtime_support::herdr::{StaticHerdr, herdr_snapshot};

use super::helpers::{agent_for_repo, observe_policies, run_planning_pass, save_state};

pub(super) const ACTIVE_STATUSES: [DecisionStatus; 3] = [
    DecisionStatus::Sent,
    DecisionStatus::Claimed,
    DecisionStatus::AwaitingHuman,
];

pub(super) struct SeedBlockedCase<'a> {
    pub(super) id_raw: &'a str,
    pub(super) terminal_id: &'a str,
    pub(super) workspace_id: &'a str,
    pub(super) pane_id: &'a str,
    pub(super) empty_status: AgentStatus,
    pub(super) state_change_seq: u64,
    pub(super) repository: Option<&'a str>,
    pub(super) baseline_repos: &'a [&'a str],
}

pub(super) fn transition_decision(
    state: &mut MachineState,
    id: &DecisionId,
    target: DecisionStatus,
    at: &Timestamp,
) -> Result<(), Box<dyn Error>> {
    if target != DecisionStatus::Pending {
        state.mark_decision_sent(id, at.clone())?;
    }
    match target {
        DecisionStatus::Pending | DecisionStatus::Sent => Ok(()),
        DecisionStatus::Claimed => {
            let claim = NonZeroU64::new(1).ok_or("claim number")?;
            state.mark_decision_claimed(id, claim, at.clone())?;
            Ok(())
        }
        DecisionStatus::AwaitingHuman => {
            state.await_decision_human(
                id,
                at.clone(),
                NonEmptyText::parse("Webhook delivery limit reached; awaiting human input")?,
            )?;
            Ok(())
        }
        DecisionStatus::Handled | DecisionStatus::Obsolete => {
            Err("unexpected terminal target status".into())
        }
    }
}

pub(super) fn insert_herdr_blocked_decision(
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

pub(super) fn seed_active_blocked_decision(
    store: &StateStore,
    t0: &Timestamp,
    case: &SeedBlockedCase<'_>,
    target_status: DecisionStatus,
    empty_blocked_state: bool,
) -> Result<DecisionId, Box<dyn Error>> {
    if empty_blocked_state {
        let mut state = MachineState::empty(RunMode::Live, t0.clone());
        let id = insert_herdr_blocked_decision(
            &mut state,
            case.id_raw,
            case.terminal_id,
            case.empty_status,
            case.state_change_seq,
            target_status,
            t0,
        )?;
        save_state(store, &state)?;
        return Ok(id);
    }

    let agent = agent_for_repo(
        case.terminal_id,
        case.workspace_id,
        case.pane_id,
        AgentStatus::Blocked,
        case.state_change_seq,
        case.repository,
    )?;
    let policies = observe_policies(case.baseline_repos)?;
    let baseline = run_planning_pass(
        store,
        t0.clone(),
        &StaticHerdr::from_snapshot(herdr_snapshot(vec![agent])?),
        &policies,
        &DisabledWakeupDispatcher,
    )?;
    let id = baseline
        .created_decisions
        .first()
        .ok_or("expected blocked decision")?
        .clone();
    let mut state = store.load_state()?.ok_or("state")?;
    transition_decision(&mut state, &id, target_status, t0)?;
    save_state(store, &state)?;
    Ok(id)
}

pub(super) fn assert_decision_retired(
    store: &StateStore,
    report: &RunReport,
    decision_id: &DecisionId,
    context: &str,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(
        report.obsoleted_decisions,
        vec![decision_id.clone()],
        "{context}"
    );
    assert_eq!(report.counters.decisions_created, 0);
    let persisted = store.load_state()?.ok_or("state")?;
    assert!(persisted.active_decision(decision_id).is_none());
    assert_eq!(
        persisted
            .historical_decision(decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}
