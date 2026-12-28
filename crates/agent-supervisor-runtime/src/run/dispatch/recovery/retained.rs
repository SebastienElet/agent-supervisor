use std::{collections::BTreeSet, num::NonZeroU32};

use agent_supervisor_domain::{AgentStatus, Timestamp, elapsed_seconds};
use agent_supervisor_process::herdr::DispatchSnapshot;
use agent_supervisor_store::{planning::CompletionConfirmation, store::MachineState};

use super::herdr;

pub(super) fn has_retained_cleanup_executions(state: &MachineState) -> bool {
    state
        .planning()
        .session_cleanups
        .values()
        .any(|record| !record.closed && record.request.is_none() && record.retained.is_some())
}

pub(super) fn observe_retained_finishes(
    snapshot: &DispatchSnapshot,
    state: &mut MachineState,
    now: &Timestamp,
    confirm_secs: NonZeroU32,
) {
    let active_terminals: BTreeSet<String> = state
        .planning()
        .executions
        .values()
        .map(|execution| execution.terminal_id.clone())
        .collect();
    for (terminal, record) in &mut state.planning_mut().session_cleanups {
        if record.closed || record.request.is_some() || active_terminals.contains(terminal) {
            continue;
        }
        let Some(retained) = record.retained.as_mut() else {
            continue;
        };
        let Some(session) = herdr::session(snapshot, terminal) else {
            continue;
        };
        if session.status == "working"
            || !matches!(session.status.as_str(), "done" | "idle")
            || session.completion_seq <= retained.before_completion
        {
            retained.completion = None;
            continue;
        }
        let Some(observed_seq) = session.completion_seq else {
            retained.completion = None;
            continue;
        };
        let same_episode = retained
            .completion
            .as_ref()
            .is_some_and(|completion| completion.completion_seq == observed_seq);
        if !same_episode {
            retained.completion = Some(CompletionConfirmation {
                observed_at: now.clone(),
                completion_seq: observed_seq,
                confirmed: false,
            });
            continue;
        }
        if let Some(completion) = retained.completion.as_mut()
            && !completion.confirmed
            && elapsed_seconds(&completion.observed_at, now)
                .is_some_and(|secs| secs >= u64::from(confirm_secs.get()))
        {
            completion.confirmed = true;
        }
    }
}

pub(super) fn prune_retained_cleanups(
    state: &mut MachineState,
    session_status: &impl Fn(&str) -> Option<AgentStatus>,
) {
    for (terminal, record) in &mut state.planning_mut().session_cleanups {
        if record.closed || record.request.is_some() || record.retained.is_none() {
            continue;
        }
        match session_status(terminal) {
            None => record.retained = None,
            Some(AgentStatus::Working) => {
                if let Some(retained) = record.retained.as_mut() {
                    retained.completion = None;
                }
            }
            Some(
                AgentStatus::Idle | AgentStatus::Done | AgentStatus::Blocked | AgentStatus::Unknown,
            ) => {}
        }
    }
}
