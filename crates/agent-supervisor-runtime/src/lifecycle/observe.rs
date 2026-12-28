mod checkout;
mod dimensions;

pub use checkout::{
    CheckoutInspection, CheckoutInspector, GitCheckoutInspector, inspect_git_checkout,
};

use agent_supervisor_domain::{
    AdapterResult, DegradedScopes, ExternalId, Forge, NonEmptyText, RepositoryId, Ticket,
    Timestamp, Tracker,
    lifecycle::{
        Observation, ObservedPullRequest, ObservedSession, Repository, SessionLifecycle,
        TicketIdentity, WorkItemEpoch, WorkItemId, WorkItemObservations,
    },
};
use agent_supervisor_process::herdr::{ActiveWorktree, HerdrSnapshot};
use agent_supervisor_store::lifecycle::{LifecycleEntry, LifecycleState, RetainedDimension};

use crate::plan::PlanPolicy;

use dimensions::{project_checkout, project_pull_request, project_session, project_ticket};

pub struct GithubObservationContext<'a> {
    pub github_adapter: Option<&'a AdapterResult>,
    pub degraded: Option<&'a DegradedScopes>,
    pub include_issues: bool,
    pub herdr: &'a HerdrSnapshot,
    pub active_worktrees: &'a [ActiveWorktree],
    pub policy: &'a PlanPolicy,
    pub now: &'a Timestamp,
    pub stale_budget_secs: u64,
}

#[must_use]
pub fn default_github_branch(id: &WorkItemId) -> String {
    format!("issue-{}-workflow", id.ticket().id().as_str())
}

#[must_use]
pub fn github_ticket_work_key(id: &WorkItemId) -> String {
    format!("{}#{}", id.repository().id(), id.ticket().id())
}

#[must_use]
pub fn github_work_item_id(ticket: &Ticket, lifecycles: &LifecycleState) -> Option<WorkItemId> {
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
        if let ObservedPullRequest::Present(pr) = value
            && entry
                .lifecycle
                .id()
                .repository()
                .matches_pull_request_key(pr.key())
            && pr.epoch() == entry.lifecycle.id().epoch()
        {
            let _ = entry.lifecycle.set_pull_request(pr.to_lifecycle());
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
