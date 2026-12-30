use crate::{
    AdapterId, AdapterResult, ErrorCode, EventId, EventSubject, ExternalId, Forge,
    POLL_INTERVAL_CODE, PartialError, PartialErrorScope, PullRequestKey, RepositoryId, Ticket,
    Tracker,
};
use std::collections::{BTreeMap, BTreeSet};
pub const GRAPHQL_ISSUES_PARTIAL_CODE: &str = "graphql_issues_partial";
pub const GRAPHQL_ISSUES_TRUNCATED_CODE: &str = "graphql_issues_truncated";
pub const BITBUCKET_BUDGET_EXHAUSTED_CODE: &str = "bitbucket_budget_exhausted";
pub const BITBUCKET_DISCUSSION_PARTIAL: &str = "bitbucket_discussion_partial";
pub const BITBUCKET_STEPS_PARTIAL: &str = "bitbucket_steps_partial";
pub const PR_HEAD_CHANGED_CODE: &str = "pr_head_changed";

#[must_use]
pub fn is_bitbucket_pr_detail_error(code: Option<&ErrorCode>) -> bool {
    matches!(
        code.map(ErrorCode::as_str),
        Some(BITBUCKET_DISCUSSION_PARTIAL | BITBUCKET_STEPS_PARTIAL)
    )
}

#[must_use]
pub fn is_deferred_read_code(code: &str) -> bool {
    matches!(
        code,
        BITBUCKET_BUDGET_EXHAUSTED_CODE | BITBUCKET_DISCUSSION_PARTIAL | BITBUCKET_STEPS_PARTIAL
    )
}

#[must_use]
pub fn is_non_error_partial_code(code: &str) -> bool {
    is_deferred_read_code(code) || matches!(code, POLL_INTERVAL_CODE | PR_HEAD_CHANGED_CODE)
}

impl AdapterResult {
    pub fn degrading_partial_errors(&self) -> impl Iterator<Item = &PartialError> {
        self.partial_errors().iter().filter(|error| {
            !(self.adapter() == AdapterId::Bitbucket
                && error.scope() == &PartialErrorScope::Adapter
                && error.code().map(ErrorCode::as_str) == Some(POLL_INTERVAL_CODE))
        })
    }
}

#[derive(Debug, Default)]
pub struct DegradedScopes {
    all_prs: bool,
    all_tickets: bool,
    prs: BTreeSet<PullRequestKey>,
    discussions: BTreeSet<PullRequestKey>,
    steps: BTreeSet<PullRequestKey>,
    repos: BTreeSet<(Forge, RepositoryId)>,
    issue_repos: BTreeSet<String>,
    tickets: BTreeSet<(Tracker, ExternalId)>,
}

impl DegradedScopes {
    #[must_use]
    pub fn from_adapter_result(result: &AdapterResult) -> Self {
        let mut degraded = Self::default();
        for err in result.degrading_partial_errors() {
            match err.scope() {
                PartialErrorScope::PullRequest {
                    forge,
                    repository,
                    number,
                } => {
                    let scopes = match err.code().map(ErrorCode::as_str) {
                        Some(BITBUCKET_DISCUSSION_PARTIAL) if *forge == Forge::Bitbucket => {
                            &mut degraded.discussions
                        }
                        Some(BITBUCKET_STEPS_PARTIAL) if *forge == Forge::Bitbucket => {
                            &mut degraded.steps
                        }
                        _ => &mut degraded.prs,
                    };
                    scopes.insert(PullRequestKey::new(*forge, repository.clone(), *number));
                }
                PartialErrorScope::Repository { forge, repository } => {
                    degraded.repos.insert((*forge, repository.clone()));
                    if *forge == Forge::Github {
                        degraded.issue_repos.insert(repository.to_string());
                    }
                }
                PartialErrorScope::GithubPullRequests { repository } => {
                    degraded.repos.insert((Forge::Github, repository.clone()));
                }
                PartialErrorScope::GithubIssues { repository } => {
                    degraded.issue_repos.insert(repository.to_string());
                }
                PartialErrorScope::Ticket { tracker, id } => {
                    degraded.tickets.insert((*tracker, id.clone()));
                }
                PartialErrorScope::HerdrWorkspace { .. } => {}
                PartialErrorScope::Adapter => {
                    let code = err.code().map(ErrorCode::as_str);
                    degraded.all_tickets = true;
                    if !matches!(
                        code,
                        Some(GRAPHQL_ISSUES_PARTIAL_CODE | GRAPHQL_ISSUES_TRUNCATED_CODE)
                    ) {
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
    pub fn covers_pr_event(&self, event: &EventId, key: &PullRequestKey) -> bool {
        self.covers_pr(key)
            || match event {
                EventId::Comment { .. } | EventId::Task { .. } => self.discussions.contains(key),
                EventId::CiRun { ci_id, .. } => {
                    ci_id.as_str().starts_with("step/") && self.steps.contains(key)
                }
                EventId::PullRequestHead { .. }
                | EventId::Review { .. }
                | EventId::Ticket { .. }
                | EventId::TicketComment { .. }
                | EventId::Herdr { .. } => false,
            }
    }

    #[must_use]
    pub fn covers_repository(&self, forge: Forge, repository: &RepositoryId) -> bool {
        self.all_prs || self.repos.contains(&(forge, repository.clone()))
    }

    #[must_use]
    pub fn covers_any_ticket(&self, tracker: Tracker) -> bool {
        self.all_tickets
            || self
                .tickets
                .iter()
                .any(|(affected, _)| *affected == tracker)
    }

    #[must_use]
    pub fn covers_ticket_pull_requests(&self, ticket: &Ticket) -> bool {
        if self.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket)) {
            return true;
        }
        ticket.tracker() == Tracker::GithubIssues
            && ticket
                .key()
                .as_str()
                .rsplit_once('#')
                .and_then(|(repo, _)| RepositoryId::parse(repo).ok())
                .is_some_and(|repo| self.covers_repository(Forge::Github, &repo))
    }

    #[must_use]
    pub fn covers_ticket(
        &self,
        tracker: Tracker,
        id: &ExternalId,
        ticket: Option<&Ticket>,
    ) -> bool {
        self.covers_ticket_key(tracker, id, ticket.map(Ticket::key))
    }

    #[must_use]
    pub fn covers_ticket_key(
        &self,
        tracker: Tracker,
        id: &ExternalId,
        key: Option<&crate::TicketKey>,
    ) -> bool {
        if self.all_tickets || self.tickets.contains(&(tracker, id.clone())) {
            return true;
        }
        if tracker == Tracker::GithubIssues {
            let Some(key) = key else {
                return !self.issue_repos.is_empty();
            };
            return key
                .as_str()
                .rsplit_once('#')
                .is_some_and(|(repo, _)| self.issue_repos.contains(repo));
        }
        false
    }
}

impl DegradedScopes {
    #[must_use]
    pub fn covers_event(
        &self,
        event: &EventId,
        refreshed_adapter: AdapterId,
        adapters: &BTreeMap<AdapterId, AdapterResult>,
    ) -> bool {
        match event.subject() {
            EventSubject::PullRequest(pr) => {
                !refreshed_adapter.supports_forge(pr.forge()) || self.covers_pr_event(event, pr)
            }
            EventSubject::Ticket { tracker, ticket_id } => {
                if !refreshed_adapter.supports_tracker(tracker) {
                    return true;
                }
                let ticket = find_ticket(adapters, tracker, ticket_id);
                self.covers_ticket(tracker, ticket_id, ticket)
            }
            EventSubject::Herdr { .. } => false,
        }
    }
}
#[must_use]
pub fn find_ticket<'a>(
    adapters: &'a BTreeMap<AdapterId, AdapterResult>,
    tracker: Tracker,
    ticket_id: &ExternalId,
) -> Option<&'a Ticket> {
    adapters.values().find_map(|adapter| {
        if !adapter.adapter().supports_tracker(tracker) {
            return None;
        }
        adapter
            .tickets()
            .iter()
            .find(|ticket| ticket.tracker() == tracker && ticket.id() == ticket_id)
    })
}
