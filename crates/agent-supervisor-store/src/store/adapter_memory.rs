use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CommitSha, DegradedScopes,
    EventId, Forge, PartialError, PullRequestKey, PullRequestState, SCHEMA_VERSION, TaskState,
    TicketKey, Timestamp, ValidationError, is_poll_interval_error,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterMemory {
    pub collected_at: Timestamp,
    pub api_consumption: ApiConsumption,
    pub events: BTreeMap<EventId, Option<TicketKey>>,
    #[serde(default)]
    pub partial_errors: Vec<PartialError>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_pull_requests: Vec<agent_supervisor_domain::PullRequest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged_pull_requests: Vec<agent_supervisor_domain::PullRequest>,
}

impl AdapterMemory {
    pub(crate) fn from_result(result: &AdapterResult) -> Self {
        let events = result
            .pull_requests()
            .iter()
            .flat_map(|pr| pr.event_ids().into_iter().map(|event| (event, None)))
            .chain(result.tickets().iter().flat_map(|ticket| {
                ticket
                    .event_ids()
                    .into_iter()
                    .map(|event| (event, Some(ticket.key().clone())))
            }))
            .collect();
        Self {
            collected_at: result.collected_at().clone(),
            api_consumption: result.api_consumption().clone(),
            events,
            partial_errors: result.partial_errors().to_vec(),
            open_pull_requests: result
                .pull_requests()
                .iter()
                .filter(|pr| pr.forge() == Forge::Bitbucket && pr.state() == PullRequestState::Open)
                .cloned()
                .collect(),
            merged_pull_requests: result
                .pull_requests()
                .iter()
                .filter(|pr| {
                    pr.forge() == Forge::Bitbucket && pr.state() == PullRequestState::Merged
                })
                .cloned()
                .collect(),
        }
    }

    pub(crate) fn reconcile(&self, result: &AdapterResult) -> (Self, Vec<EventId>) {
        let mut next = Self::from_result(result);
        let scopes = DegradedScopes::from_adapter_result(result);
        let events = result
            .event_ids()
            .into_iter()
            .filter(|event| !self.events.contains_key(event))
            .collect();
        for (event, key) in &self.events {
            let retain = match event {
                EventId::PullRequestHead { pr, .. }
                | EventId::CiRun { pr, .. }
                | EventId::Review { pr, .. }
                | EventId::Comment { pr, .. }
                | EventId::Task { pr, .. } => scopes.covers_pr_event(event, pr),
                EventId::Ticket {
                    tracker, ticket_id, ..
                }
                | EventId::TicketComment {
                    tracker, ticket_id, ..
                } => scopes.covers_ticket_key(*tracker, ticket_id, key.as_ref()),
                EventId::Herdr { .. } => false,
            };
            if retain {
                next.events.insert(event.clone(), key.clone());
            }
        }
        let mut merged: BTreeMap<_, _> = self
            .merged_pull_requests
            .iter()
            .cloned()
            .map(|pr| (pr.key(), pr))
            .collect();
        merged.extend(
            next.merged_pull_requests
                .into_iter()
                .map(|pr| (pr.key(), pr)),
        );
        for pr in &next.open_pull_requests {
            merged.remove(&pr.key());
        }
        let mut merged: Vec<_> = merged.into_values().collect();
        merged.sort_by(|left, right| right.updated_at().cmp(left.updated_at()));
        merged.truncate(100);
        next.merged_pull_requests = merged;
        (next, events)
    }

    pub fn pull_requests(&self) -> impl Iterator<Item = &agent_supervisor_domain::PullRequestKey> {
        self.events.keys().filter_map(|event| {
            if let EventId::PullRequestHead { pr, .. } = event {
                Some(pr)
            } else {
                None
            }
        })
    }

    #[must_use]
    pub fn pull_request_heads(&self) -> BTreeMap<PullRequestKey, CommitSha> {
        self.events
            .keys()
            .filter_map(|event| {
                if let EventId::PullRequestHead { pr, head_sha } = event {
                    Some((pr.clone(), head_sha.clone()))
                } else {
                    None
                }
            })
            .collect()
    }

    #[must_use]
    pub fn open_task_pull_requests(&self) -> BTreeSet<PullRequestKey> {
        self.events
            .keys()
            .filter_map(|event| {
                if let EventId::Task {
                    pr,
                    state: TaskState::Open,
                    ..
                } = event
                {
                    Some(pr.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn tickets(&self) -> impl Iterator<Item = &TicketKey> {
        self.events.iter().filter_map(|(event, key)| {
            if matches!(event, EventId::Ticket { .. }) {
                key.as_ref()
            } else {
                None
            }
        })
    }

    pub(crate) fn validate(&self, adapter: AdapterId) -> Result<(), super::StoreError> {
        let mut seen_prs = BTreeSet::new();
        let valid_prs = self.open_pull_requests.iter().all(|pr| {
            adapter.supports_forge(pr.forge())
                && pr.forge() == Forge::Bitbucket
                && pr.state() == PullRequestState::Open
                && seen_prs.insert(pr.key())
        }) && self.merged_pull_requests.iter().all(|pr| {
            adapter.supports_forge(pr.forge())
                && pr.forge() == Forge::Bitbucket
                && pr.state() == PullRequestState::Merged
                && seen_prs.insert(pr.key())
        });
        let valid = valid_prs
            && self.polling_result(adapter).is_ok()
            && self.events.iter().all(|(event, key)| match event {
                EventId::PullRequestHead { pr, .. }
                | EventId::CiRun { pr, .. }
                | EventId::Review { pr, .. }
                | EventId::Comment { pr, .. }
                | EventId::Task { pr, .. } => adapter.supports_forge(pr.forge()) && key.is_none(),
                EventId::Ticket { tracker, .. } | EventId::TicketComment { tracker, .. } => {
                    adapter.supports_tracker(*tracker) && key.is_some()
                }
                EventId::Herdr { .. } => false,
            });
        if valid {
            Ok(())
        } else {
            Err(super::StoreError::InvalidCombination {
                reason: "adapter memory contains an event or polling scope inconsistent with its adapter",
            })
        }
    }

    /// # Errors
    /// Returns a validation error if the persisted polling metadata is invalid for the adapter.
    pub fn polling_result(&self, adapter: AdapterId) -> Result<AdapterResult, ValidationError> {
        let non_poll_errors: Vec<_> = self
            .partial_errors
            .iter()
            .filter(|error| !is_poll_interval_error(error))
            .cloned()
            .collect();
        let surface = AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter,
            collected_at: self.collected_at.clone(),
            api_consumption: self.api_consumption.clone(),
            pull_requests: Vec::new(),
            tickets: Vec::new(),
            partial_errors: non_poll_errors,
        })?;
        let scopes = DegradedScopes::from_adapter_result(&surface);
        AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter,
            collected_at: self.collected_at.clone(),
            api_consumption: self.api_consumption.clone(),
            pull_requests: self
                .open_pull_requests
                .iter()
                .chain(&self.merged_pull_requests)
                .filter(|pr| !scopes.covers_pr(&pr.key()))
                .cloned()
                .collect(),
            tickets: Vec::new(),
            partial_errors: self.partial_errors.clone(),
        })
    }
}
