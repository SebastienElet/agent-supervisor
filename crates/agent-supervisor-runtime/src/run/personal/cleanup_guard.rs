use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{AdapterResult, EventId, Ticket, Timestamp, find_ticket};
use agent_supervisor_store::{
    cleanup::SessionCleanup,
    planning::PlanState,
    store::{DecisionId, DecisionStatus, MachineState},
};

use crate::run::{
    KIND_POST_MERGE_VALIDATION, KIND_TICKET_UPDATE, evaluate::KIND_ISSUE_START,
    pr_links::ready_cleanup_merged_with_results,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::run) enum TicketCleanupBlock {
    None,
    Pending,
    Closed,
    LegacyAmbiguous { terminals: Vec<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordCleanupBlock {
    None,
    Pending,
    Closed,
    LegacyAmbiguous,
}

pub(crate) fn ticket_event_from_decision(
    state: &MachineState,
    decision_id: &str,
) -> Option<EventId> {
    let decision = DecisionId::parse(decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))?;
    if let Some(event) = decision
        .event_ids()
        .iter()
        .find(|event| matches!(event, EventId::Ticket { .. }))
    {
        return Some(event.clone());
    }
    let (tracker, ticket_id) = decision.event_ids().iter().find_map(EventId::ticket)?;
    find_ticket(state.adapters(), tracker, ticket_id).map(Ticket::event_id)
}

pub(crate) fn ticket_event_for_decision(
    state: &MachineState,
    decision_id: &str,
    work_id: &str,
) -> Option<EventId> {
    if work_id.starts_with("pr:") {
        return None;
    }
    ticket_event_from_decision(state, decision_id).or_else(|| {
        state
            .adapters()
            .values()
            .flat_map(AdapterResult::tickets)
            .find(|ticket| ticket.key().as_str() == work_id)
            .map(Ticket::event_id)
    })
}

pub(in crate::run) fn classify_ticket_cleanup_block(
    state: &MachineState,
    results: &[AdapterResult],
    ticket: &Ticket,
) -> TicketCleanupBlock {
    let mut closed = false;
    let mut ambiguous_terminals = Vec::new();
    for (terminal, record) in &state.planning().session_cleanups {
        match record_cleanup_block(state, results, ticket, terminal, record) {
            RecordCleanupBlock::None => {}
            RecordCleanupBlock::Pending => return TicketCleanupBlock::Pending,
            RecordCleanupBlock::Closed => closed = true,
            RecordCleanupBlock::LegacyAmbiguous => ambiguous_terminals.push(terminal.clone()),
        }
    }
    if closed {
        TicketCleanupBlock::Closed
    } else if !ambiguous_terminals.is_empty() {
        TicketCleanupBlock::LegacyAmbiguous {
            terminals: ambiguous_terminals,
        }
    } else {
        TicketCleanupBlock::None
    }
}

pub(crate) fn retain_blocking_session_cleanups(state: &MachineState, planning: &mut PlanState) {
    let tickets_by_work: BTreeMap<&str, &Ticket> = state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .map(|ticket| (ticket.key().as_str(), ticket))
        .collect();
    planning.session_cleanups.retain(|terminal, record| {
        tickets_by_work.get(record.work_id.as_str()).map_or_else(
            || {
                record.blocks_ticket_start()
                    && (!record.requires_publication_check()
                        || ready_cleanup_merged_with_results(state, &[], record))
            },
            |ticket| {
                record_cleanup_block(state, &[], ticket, terminal, record)
                    != RecordCleanupBlock::None
            },
        )
    });
}

fn record_cleanup_block(
    state: &MachineState,
    results: &[AdapterResult],
    ticket: &Ticket,
    terminal: &str,
    record: &SessionCleanup,
) -> RecordCleanupBlock {
    if record.work_id != ticket.key().as_str() || !record.blocks_ticket_start() {
        return RecordCleanupBlock::None;
    }
    if !record.closed {
        return RecordCleanupBlock::Pending;
    }
    let current_event = ticket.event_id();
    if record.requires_publication_check() {
        if !ready_cleanup_merged_with_results(state, results, record) {
            return RecordCleanupBlock::None;
        }
        return match &record.delivered_event {
            Some(delivered) if delivered == &current_event => RecordCleanupBlock::Closed,
            Some(_) => RecordCleanupBlock::None,
            None => legacy_ready_cleanup_block(state, ticket, terminal, record, &current_event),
        };
    }
    if let Some(delivered) = &record.delivered_event {
        return if delivered == &current_event {
            RecordCleanupBlock::Closed
        } else {
            RecordCleanupBlock::None
        };
    }
    legacy_closed_cleanup_block(state, ticket, terminal, record, &current_event)
}

fn legacy_ready_cleanup_block(
    state: &MachineState,
    ticket: &Ticket,
    terminal: &str,
    record: &SessionCleanup,
    current_event: &EventId,
) -> RecordCleanupBlock {
    let proven = stored_execution_proof_events(state, ticket, terminal, record);
    if proven.is_empty() {
        return RecordCleanupBlock::Closed;
    }
    if proven.contains(current_event)
        || latest_closing_event_at(&record.events)
            .is_some_and(|closed| ticket.updated_at().instant() <= closed.instant())
    {
        RecordCleanupBlock::Closed
    } else {
        RecordCleanupBlock::None
    }
}

fn legacy_closed_cleanup_block(
    state: &MachineState,
    ticket: &Ticket,
    terminal: &str,
    record: &SessionCleanup,
    current_event: &EventId,
) -> RecordCleanupBlock {
    let closed_at = latest_closing_event_at(&record.events);
    let proven = stored_execution_proof_events(state, ticket, terminal, record);
    if proven.is_empty() {
        return if closed_at.is_some_and(|closed| ticket.updated_at().instant() > closed.instant()) {
            RecordCleanupBlock::None
        } else {
            RecordCleanupBlock::LegacyAmbiguous
        };
    }
    if proven.contains(current_event)
        || closed_at.is_some_and(|closed| ticket.updated_at().instant() <= closed.instant())
    {
        RecordCleanupBlock::Closed
    } else {
        RecordCleanupBlock::None
    }
}

fn stored_execution_proof_events(
    state: &MachineState,
    ticket: &Ticket,
    terminal: &str,
    record: &SessionCleanup,
) -> BTreeSet<EventId> {
    let mut proven = BTreeSet::new();
    let mut collect_decision = |decision_id: &str| {
        if let Some(decision) = DecisionId::parse(decision_id)
            .ok()
            .and_then(|id| state.find_decision(&id))
        {
            for event in decision.event_ids() {
                if matches_ticket(event, ticket) {
                    proven.insert(event.clone());
                }
            }
        }
    };
    if let Some(execution) = state
        .planning()
        .executions
        .get(record.work_id.as_str())
        .filter(|execution| execution.terminal_id == terminal)
    {
        collect_decision(&execution.decision_id);
    }
    if let Some(retained) = &record.retained {
        collect_decision(&retained.decision_id);
    }
    if !proven.is_empty() {
        return proven;
    }
    let closed_at = latest_closing_event_at(&record.events);
    for decision in state.history() {
        if decision.status() != DecisionStatus::Handled
            || crate::run::dispatch::is_notification(decision)
            || decision.kind().as_str() == KIND_POST_MERGE_VALIDATION
            || !(matches!(
                decision.kind().as_str(),
                KIND_ISSUE_START | KIND_TICKET_UPDATE
            ) || decision.id().as_str().starts_with("relaunch-"))
        {
            continue;
        }
        if closed_at.is_some_and(|closed| decision.created_at() > closed) {
            continue;
        }
        for event in decision.event_ids() {
            if matches_ticket(event, ticket) {
                proven.insert(event.clone());
            }
        }
    }
    proven
}

fn matches_ticket(event: &EventId, ticket: &Ticket) -> bool {
    matches!(
        event,
        EventId::Ticket {
            tracker, ticket_id, ..
        } if *tracker == ticket.tracker() && ticket_id == ticket.id()
    )
}

fn latest_closing_event_at(
    events: &[agent_supervisor_store::cleanup::CleanupEvent],
) -> Option<&Timestamp> {
    events
        .iter()
        .filter(|event| event.outcome.starts_with("closed:"))
        .map(|event| &event.at)
        .max()
}
