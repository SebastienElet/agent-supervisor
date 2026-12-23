use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::state::{
    AdapterResult, ApiConsumption, EventId, PartialErrorScope, PullRequest, PullRequestKey, Ticket,
    Tracker,
};

use super::{POLL_INTERVAL_CODE, is_rate_limit_skipped};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DigestSnapshot {
    pub pull_requests: Vec<PullRequest>,
    pub tickets: Vec<Ticket>,
    pub api_consumption: Option<ApiConsumption>,
}

impl DigestSnapshot {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            pull_requests: Vec::new(),
            tickets: Vec::new(),
            api_consumption: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconciledDigest {
    pub snapshot: DigestSnapshot,
    pub new_events: Vec<EventId>,
    pub skipped: bool,
}

pub use agent_supervisor_domain::DegradedScopes;

/// Reconciles a previous [`DigestSnapshot`] with a fresh [`AdapterResult`].
///
/// Any PR, repository, or ticket covered by `current.partial_errors()` retains its previous
/// state and emits zero new events. Untouched items are updated and emit only newly observed
/// [`EventId`]s.
#[must_use]
pub fn reconcile_snapshot(previous: &DigestSnapshot, current: &AdapterResult) -> ReconciledDigest {
    if current.partial_errors().iter().any(|error| {
        error.scope() == &PartialErrorScope::Adapter
            && error.code().map(crate::state::ErrorCode::as_str) == Some(POLL_INTERVAL_CODE)
    }) {
        return ReconciledDigest {
            snapshot: DigestSnapshot {
                api_consumption: Some(current.api_consumption().clone()),
                ..previous.clone()
            },
            new_events: Vec::new(),
            skipped: true,
        };
    }
    let skipped = is_rate_limit_skipped(current);
    let policy = DegradedScopes::from_adapter_result(current);

    let previous_prs: BTreeMap<PullRequestKey, &PullRequest> = previous
        .pull_requests
        .iter()
        .map(|pr| (pr.key(), pr))
        .collect();
    let previous_tickets: BTreeMap<(Tracker, &str), &Ticket> = previous
        .tickets
        .iter()
        .map(|ticket| ((ticket.tracker(), ticket.id().as_str()), ticket))
        .collect();

    let mut next_prs = Vec::new();
    let mut seen_prs = BTreeSet::new();
    let mut new_events = Vec::new();

    for pr in current.pull_requests() {
        let key = pr.key();
        let prev_events: BTreeSet<EventId> = previous_prs
            .get(&key)
            .map(|prev| prev.event_ids().into_iter().collect())
            .unwrap_or_default();
        for event_id in pr.event_ids() {
            if !prev_events.contains(&event_id) {
                new_events.push(event_id);
            }
        }
        seen_prs.insert(key);
        next_prs.push(pr.clone());
    }

    for prev_pr in &previous.pull_requests {
        let key = prev_pr.key();
        if !seen_prs.contains(&key) && policy.covers_pr(&key) {
            seen_prs.insert(key);
            next_prs.push(prev_pr.clone());
        }
    }

    let mut next_tickets = Vec::new();
    let mut seen_tickets = BTreeSet::new();

    for ticket in current.tickets() {
        let key = (ticket.tracker(), ticket.id().as_str());
        let previous_events: BTreeSet<EventId> = previous_tickets
            .get(&key)
            .map(|previous| previous.event_ids().into_iter().collect())
            .unwrap_or_default();
        new_events.extend(
            ticket
                .event_ids()
                .into_iter()
                .filter(|event| !previous_events.contains(event)),
        );
        seen_tickets.insert(key);
        next_tickets.push(ticket.clone());
    }

    for prev_ticket in &previous.tickets {
        let key = (prev_ticket.tracker(), prev_ticket.id().as_str());
        if !seen_tickets.contains(&key)
            && policy.covers_ticket(prev_ticket.tracker(), prev_ticket.id(), Some(prev_ticket))
        {
            seen_tickets.insert(key);
            next_tickets.push(prev_ticket.clone());
        }
    }

    ReconciledDigest {
        snapshot: DigestSnapshot {
            pull_requests: next_prs,
            tickets: next_tickets,
            api_consumption: Some(current.api_consumption().clone()),
        },
        new_events,
        skipped,
    }
}
