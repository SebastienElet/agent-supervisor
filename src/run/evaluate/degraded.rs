use super::find_ticket;
pub use crate::digest::DegradedScopes;
use crate::state::{AdapterId, AdapterResult, EventId};
use std::collections::BTreeMap;

impl DegradedScopes {
    #[must_use]
    pub fn covers_event(
        &self,
        event: &EventId,
        refreshed_adapter: AdapterId,
        adapters: &BTreeMap<AdapterId, AdapterResult>,
    ) -> bool {
        match event {
            EventId::PullRequestHead { pr, .. }
            | EventId::CiRun { pr, .. }
            | EventId::Review { pr, .. }
            | EventId::Comment { pr, .. }
            | EventId::Task { pr, .. } => {
                !refreshed_adapter.supports_forge(pr.forge()) || self.covers_pr(pr)
            }
            EventId::Ticket {
                tracker, ticket_id, ..
            }
            | EventId::TicketComment {
                tracker, ticket_id, ..
            } => {
                if !refreshed_adapter.supports_tracker(*tracker) {
                    return true;
                }
                let ticket = find_ticket(adapters, *tracker, ticket_id);
                self.covers_ticket(*tracker, ticket_id, ticket)
            }
            EventId::Herdr { .. } => false,
        }
    }
}
