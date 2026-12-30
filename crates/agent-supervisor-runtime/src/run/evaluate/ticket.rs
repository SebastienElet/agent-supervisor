use super::{DegradedScopes, ReevaluationOutcome, find_ticket};
use agent_supervisor_domain::{AdapterId, AdapterResult, AgentStatus, EventId, TicketState};
use std::collections::BTreeMap;

pub(super) fn evaluate_finished_without_pr(
    event_ids: &[EventId],
    degraded: &DegradedScopes,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
    session_status: Option<AgentStatus>,
) -> ReevaluationOutcome {
    if session_status == Some(AgentStatus::Working) {
        return ReevaluationOutcome::Obsolete {
            reason: "Bound Herdr session resumed working".to_owned(),
        };
    }
    for event in event_ids {
        let EventId::Ticket {
            tracker, ticket_id, ..
        } = event
        else {
            continue;
        };
        let Some(ticket) = find_ticket(adapters, *tracker, ticket_id) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("ticket `{tracker}:{ticket_id}` is no longer present"),
            };
        };
        if degraded.covers_ticket_pull_requests(ticket) {
            return ReevaluationOutcome::DeferredDegraded;
        }
        if !ticket.state().is_open_for_work() {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "ticket `{tracker}:{ticket_id}` is now in state `{}`",
                    ticket.state()
                ),
            };
        }
        if ticket.has_open_pull_request() || !ticket.scheduling().linked_pull_requests.is_empty() {
            return ReevaluationOutcome::Obsolete {
                reason: "Issue already has a linked pull request".to_owned(),
            };
        }
        if ticket.forge_pull_requests_unavailable()
            || !ticket.scheduling().unresolved_pull_requests.is_empty()
        {
            return ReevaluationOutcome::DeferredDegraded;
        }
        if ticket.scheduling().dependencies.iter().any(|dependency| {
            dependency.resolution != agent_supervisor_domain::DependencyResolution::Completed
        }) {
            return ReevaluationOutcome::Obsolete {
                reason: "Ticket is waiting on unresolved blocking dependencies".to_owned(),
            };
        }
        return ReevaluationOutcome::Justified;
    }

    ReevaluationOutcome::Obsolete {
        reason: "finished_without_pr decision lacks a ticket event".to_owned(),
    }
}

pub(super) fn evaluate_cleanup_revision_ambiguous(
    event_ids: &[EventId],
    degraded: &DegradedScopes,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    for event in event_ids {
        let EventId::Ticket {
            tracker, ticket_id, ..
        } = event
        else {
            continue;
        };
        let Some(ticket) = find_ticket(adapters, *tracker, ticket_id) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("ticket `{tracker}:{ticket_id}` is no longer present"),
            };
        };
        if degraded.covers_ticket_pull_requests(ticket) {
            return ReevaluationOutcome::DeferredDegraded;
        }
        if !ticket.state().is_open_for_work() {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "ticket `{tracker}:{ticket_id}` is now in state `{}`",
                    ticket.state()
                ),
            };
        }
        if ticket.has_open_pull_request() || !ticket.scheduling().linked_pull_requests.is_empty() {
            return ReevaluationOutcome::Obsolete {
                reason: "Issue already has a linked pull request".to_owned(),
            };
        }
        if ticket.forge_pull_requests_unavailable()
            || !ticket.scheduling().unresolved_pull_requests.is_empty()
        {
            return ReevaluationOutcome::DeferredDegraded;
        }
        if ticket.scheduling().dependencies.iter().any(|dependency| {
            dependency.resolution != agent_supervisor_domain::DependencyResolution::Completed
        }) {
            return ReevaluationOutcome::Obsolete {
                reason: "Ticket is waiting on unresolved blocking dependencies".to_owned(),
            };
        }
        return ReevaluationOutcome::Justified;
    }

    ReevaluationOutcome::Obsolete {
        reason: "cleanup_revision_ambiguous decision lacks a ticket event".to_owned(),
    }
}

pub(super) fn evaluate_ticket_update(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    for event in event_ids {
        let EventId::Ticket {
            tracker,
            ticket_id,
            state,
            updated_at,
        } = event
        else {
            continue;
        };
        let Some(ticket) = find_ticket(adapters, *tracker, ticket_id) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("ticket `{tracker}:{ticket_id}` is no longer present"),
            };
        };
        if is_terminal_ticket_state(ticket.state()) {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "ticket `{tracker}:{ticket_id}` is now in terminal state `{}`",
                    ticket.state()
                ),
            };
        }
        if ticket.has_open_pull_request() {
            return ReevaluationOutcome::Obsolete {
                reason: "Issue already has an open pull request".to_owned(),
            };
        }
        if ticket.state() != state || ticket.updated_at() != updated_at {
            return ReevaluationOutcome::Obsolete {
                reason: format!("ticket `{tracker}:{ticket_id}` was superseded by a newer update"),
            };
        }
        return ReevaluationOutcome::Justified;
    }

    ReevaluationOutcome::Obsolete {
        reason: "ticket_update decision lacks a ticket event".to_owned(),
    }
}

pub(super) fn evaluate_post_merge_validation(
    event_ids: &[EventId],
    degraded: &DegradedScopes,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    for event in event_ids {
        let EventId::Ticket {
            tracker, ticket_id, ..
        } = event
        else {
            continue;
        };
        if *tracker != agent_supervisor_domain::Tracker::Linear {
            return ReevaluationOutcome::Obsolete {
                reason: "post_merge_validation applies only to Linear tickets".to_owned(),
            };
        }
        let Some(ticket) = find_ticket(adapters, *tracker, ticket_id) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("ticket `{tracker}:{ticket_id}` is no longer present"),
            };
        };
        if degraded.covers_ticket_pull_requests(ticket) {
            return ReevaluationOutcome::DeferredDegraded;
        }
        if ticket.state().as_str() != "in_progress" {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "ticket `{tracker}:{ticket_id}` is now in state `{}`",
                    ticket.state()
                ),
            };
        }
        if ticket.has_open_pull_request() || !ticket.scheduling().linked_pull_requests.is_empty() {
            return ReevaluationOutcome::Obsolete {
                reason: "Issue already has an open pull request".to_owned(),
            };
        }
        if ticket.forge_pull_requests_unavailable()
            || !ticket.scheduling().unresolved_pull_requests.is_empty()
        {
            return ReevaluationOutcome::DeferredDegraded;
        }
        return ReevaluationOutcome::Justified;
    }

    ReevaluationOutcome::Obsolete {
        reason: "post_merge_validation decision lacks a ticket event".to_owned(),
    }
}

pub(super) fn is_terminal_ticket_state(state: &TicketState) -> bool {
    matches!(
        state.as_str(),
        "closed" | "done" | "canceled" | "cancelled" | "completed"
    )
}

pub(super) fn evaluate_ticket_comment(
    events: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    if events.iter().any(|event| {
        let EventId::TicketComment {
            tracker,
            ticket_id,
            comment_id,
        } = event
        else {
            return false;
        };
        find_ticket(adapters, *tracker, ticket_id).is_some_and(|ticket| {
            !is_terminal_ticket_state(ticket.state())
                && ticket
                    .comments()
                    .iter()
                    .any(|comment| comment.id() == comment_id)
        })
    }) {
        ReevaluationOutcome::Justified
    } else {
        ReevaluationOutcome::Obsolete {
            reason: "ticket comment is absent or ticket is terminal".to_owned(),
        }
    }
}
