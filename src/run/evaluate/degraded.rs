use super::find_ticket;
use crate::digest::{
    GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE, RATE_LIMIT_LOW_CODE,
};
use crate::state::{
    AdapterId, AdapterResult, ErrorCode, EventId, ExternalId, Forge, PartialErrorScope,
    PullRequestKey, RepositoryId, Ticket, Tracker,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub struct DegradedScopes {
    all_prs: bool,
    all_tickets: bool,
    prs: BTreeSet<PullRequestKey>,
    repos: BTreeSet<(Forge, RepositoryId)>,
    tickets: BTreeSet<(Tracker, ExternalId)>,
}

impl DegradedScopes {
    #[must_use]
    pub fn from_adapter_result(result: &AdapterResult) -> Self {
        let mut degraded = Self::default();
        for err in result.partial_errors() {
            match err.scope() {
                PartialErrorScope::PullRequest {
                    forge,
                    repository,
                    number,
                } => {
                    degraded
                        .prs
                        .insert(PullRequestKey::new(*forge, repository.clone(), *number));
                }
                PartialErrorScope::Repository { forge, repository } => {
                    degraded.repos.insert((*forge, repository.clone()));
                }
                PartialErrorScope::Ticket { tracker, id } => {
                    degraded.tickets.insert((*tracker, id.clone()));
                }
                PartialErrorScope::Adapter => {
                    let code = err.code().map(ErrorCode::as_str);
                    degraded.all_tickets = true;
                    if !matches!(
                        code,
                        Some(GRAPHQL_ISSUES_PARTIAL_CODE | GRAPHQL_ISSUES_TRUNCATED_CODE)
                    ) || code == Some(RATE_LIMIT_LOW_CODE)
                    {
                        degraded.all_prs = true;
                    }
                }
            }
        }
        degraded
    }

    #[must_use]
    pub fn covers_pr(&self, key: &PullRequestKey) -> bool {
        self.all_prs
            || self.prs.contains(key)
            || self
                .repos
                .contains(&(key.forge(), key.repository().clone()))
    }

    #[must_use]
    pub fn covers_ticket(
        &self,
        tracker: Tracker,
        id: &ExternalId,
        ticket: Option<&Ticket>,
    ) -> bool {
        if self.all_tickets || self.tickets.contains(&(tracker, id.clone())) {
            return true;
        }
        if tracker == Tracker::GithubIssues
            && let Some(ticket) = ticket
        {
            let key = ticket.key().as_str();
            return self.repos.iter().any(|(forge, repo)| {
                *forge == Forge::Github
                    && key
                        .strip_prefix(repo.as_str())
                        .is_some_and(|rest| rest.starts_with('#'))
            });
        }
        false
    }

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
