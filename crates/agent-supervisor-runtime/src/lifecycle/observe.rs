mod checkout;
mod dimensions;

pub use checkout::{
    CheckoutInspection, CheckoutInspector, GitCheckoutInspector, inspect_git_checkout,
};

use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{
    AdapterResult, DegradedScopes, ExternalId, Forge, NonEmptyText, PullRequest, RepositoryId,
    Ticket, Timestamp, Tracker,
    lifecycle::{
        EpochPullRequest, Observation, ObservedPullRequest, ObservedSession, Repository,
        SessionLifecycle, TicketIdentity, WorkItemEpoch, WorkItemId, WorkItemObservations,
    },
    naming::default_github_issue_branch,
};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::lifecycle::{LifecycleEntry, LifecycleState, RetainedDimension};

use crate::plan::PlanPolicy;

use dimensions::{project_checkout, project_pull_request, project_session, project_ticket};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubAdapterScope {
    pub repositories: BTreeSet<RepositoryId>,
    pub include_issues: bool,
}

pub struct GithubObservationContext<'a> {
    pub github_adapter: Option<&'a AdapterResult>,
    pub degraded: Option<&'a DegradedScopes>,
    pub include_issues: bool,
    pub scoped_repositories: Option<&'a BTreeSet<RepositoryId>>,
    pub herdr: &'a HerdrSnapshot,
    pub active_worktrees: &'a [ActiveWorktree],
    pub policy: &'a PlanPolicy,
    pub now: &'a Timestamp,
    pub stale_budget_secs: u64,
}

impl GithubObservationContext<'_> {
    #[must_use]
    pub(super) fn covers_repository(&self, repository: &RepositoryId) -> bool {
        if let Some(repos) = self.scoped_repositories {
            return repos
                .iter()
                .any(|repo| repo.as_str().eq_ignore_ascii_case(repository.as_str()));
        }
        self.policy
            .repositories
            .keys()
            .any(|repo| repo.as_str().eq_ignore_ascii_case(repository.as_str()))
    }
}

#[must_use]
pub(super) fn default_github_branch(id: &WorkItemId) -> String {
    default_github_issue_branch(id.ticket().id().as_str())
}

pub(super) fn expected_github_branch(entry: &LifecycleEntry) -> String {
    entry
        .lifecycle
        .pull_request()
        .published()
        .and_then(|pr| pr.source_branch().map(|b| b.as_str().to_owned()))
        .unwrap_or_else(|| default_github_branch(entry.lifecycle.id()))
}

pub(super) fn find_linked_pull_request<'a>(
    adapter: &'a AdapterResult,
    ticket: &Ticket,
) -> Option<&'a PullRequest> {
    for linked in &ticket.scheduling().linked_pull_requests {
        if let Some(pr) = adapter
            .pull_requests()
            .iter()
            .find(|pr| pr.key().to_string() == *linked)
        {
            return Some(pr);
        }
    }
    None
}

pub(super) fn collect_github_work_items_by_repo(
    lifecycles: &LifecycleState,
    github_adapter: Option<&AdapterResult>,
    repos: &BTreeSet<&RepositoryId>,
    only_work: Option<&str>,
) -> BTreeMap<RepositoryId, BTreeSet<WorkItemId>> {
    let mut work_items_by_repo: BTreeMap<RepositoryId, BTreeSet<WorkItemId>> = BTreeMap::new();
    for entry in lifecycles.items().values() {
        let id = entry.lifecycle.id();
        if id.repository().forge() == Forge::Github && repos.contains(id.repository().id()) {
            work_items_by_repo
                .entry(id.repository().id().clone())
                .or_default()
                .insert(id.clone());
        }
    }
    if let Some(adapter) = github_adapter {
        for ticket in adapter.tickets() {
            if let Some(id) = github_work_item_id(ticket, lifecycles)
                && repos.contains(id.repository().id())
            {
                if only_work.is_some_and(|only| only != github_ticket_work_key(&id)) {
                    continue;
                }
                work_items_by_repo
                    .entry(id.repository().id().clone())
                    .or_default()
                    .insert(id);
            }
        }
    }
    work_items_by_repo
}

pub(super) fn absorb_observed_pull_request(entry: &mut LifecycleEntry, pr: &EpochPullRequest) {
    if entry
        .lifecycle
        .id()
        .repository()
        .matches_pull_request_key(pr.key())
        && pr.epoch() == entry.lifecycle.id().epoch()
    {
        let _ = entry.lifecycle.set_pull_request(pr.to_lifecycle());
    }
}

#[must_use]
pub(super) fn github_ticket_work_key(id: &WorkItemId) -> String {
    format!("{}#{}", id.repository().id(), id.ticket().id())
}

#[must_use]
pub(super) fn github_work_item_id(
    ticket: &Ticket,
    lifecycles: &LifecycleState,
) -> Option<WorkItemId> {
    if ticket.tracker() != Tracker::GithubIssues {
        return None;
    }
    let (repo_raw, number_raw) = ticket.key().as_str().rsplit_once('#')?;
    let repo_id = RepositoryId::parse(repo_raw).ok()?;
    let number = ExternalId::parse(number_raw).ok()?;
    let repo = Repository::new(Forge::Github, repo_id);
    let identity = TicketIdentity::new(Tracker::GithubIssues, number);
    let epoch = lifecycles
        .latest_for_ticket(&repo, &identity)
        .map_or(WorkItemEpoch::INITIAL, |entry| entry.lifecycle.id().epoch());
    Some(WorkItemId::new(repo, identity, epoch))
}

#[must_use]
pub fn project_github_observations(
    entry: &LifecycleEntry,
    ctx: &GithubObservationContext<'_>,
    checkout: CheckoutInspection,
) -> WorkItemObservations {
    let id = entry.lifecycle.id();
    WorkItemObservations {
        ticket: project_ticket(id, &entry.retained, ctx),
        pull_request: project_pull_request(entry, ctx),
        session: project_session(entry, ctx),
        checkout: project_checkout(&entry.retained, ctx, checkout),
    }
}

pub fn absorb_observations(
    entry: &mut LifecycleEntry,
    observations: &WorkItemObservations,
    now: &Timestamp,
) {
    if let Observation::Fresh { value, observed_at } = &observations.ticket {
        entry.retained.ticket = Some(RetainedDimension::new(value.clone(), observed_at.clone()));
    }
    if let Observation::Fresh { value, observed_at } = &observations.pull_request {
        entry.retained.pull_request =
            Some(RetainedDimension::new(value.clone(), observed_at.clone()));
        if let ObservedPullRequest::Present(pr) = value {
            absorb_observed_pull_request(entry, pr);
        }
    }
    if let Observation::Fresh { value, observed_at } = &observations.session {
        entry.retained.session = Some(RetainedDimension::new(value.clone(), observed_at.clone()));
        match value {
            ObservedSession::Live {
                terminal_id,
                session_id,
                status,
                completion_seq,
            } => {
                let updated = entry.lifecycle.session().observe_live_turn(
                    terminal_id.clone(),
                    session_id.clone(),
                    *status,
                    *completion_seq,
                    observed_at.clone(),
                );
                entry.lifecycle.set_session(updated);
            }
            ObservedSession::Absent => match entry.lifecycle.session().clone() {
                SessionLifecycle::Active { terminal_id, .. }
                | SessionLifecycle::CompletionPendingConfirmation { terminal_id, .. } => {
                    if let Ok(reason) =
                        NonEmptyText::parse("session no longer present in Herdr snapshot")
                    {
                        entry.lifecycle.set_session(SessionLifecycle::Lost {
                            terminal_id: Some(terminal_id),
                            lost_at: now.clone(),
                            reason,
                        });
                    }
                }
                SessionLifecycle::None
                | SessionLifecycle::Starting { .. }
                | SessionLifecycle::CompletionConfirmed { .. }
                | SessionLifecycle::Lost { .. } => {}
            },
        }
    }
    if let Observation::Fresh { value, observed_at } = &observations.checkout {
        entry.retained.checkout = Some(RetainedDimension::new(value.clone(), observed_at.clone()));
    }
    entry.updated_at = now.clone();
}
