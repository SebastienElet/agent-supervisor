mod local;

pub(super) use local::{project_checkout, project_session};

use agent_supervisor_collect::{github::is_rate_limit_skipped, polling::POLL_INTERVAL_CODE};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, DegradedScopes, DependencyResolution, ErrorCode, Forge,
    PartialErrorScope, PullRequest, PullRequestState, RepositoryId, Ticket, TicketKey, TicketState,
    Tracker,
    lifecycle::{
        EpochPullRequest, Observation, ObservationCoverage, ObservedPullRequest,
        ObservedPullRequestState, ObservedTicket, PullRequestLifecycle, UnknownReason, WorkItemId,
    },
};
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_store::lifecycle::{
    LifecycleEntry, RetainedDimension, RetainedWorkItemObservations,
};

use crate::plan::PlanPolicy;

use super::{GithubObservationContext, find_linked_pull_request, github_ticket_work_key};
use local::{retain_or_unknown, retain_with_coverage, text_or_fallback};

fn github_adapter_or_retain<'a, T: Clone>(
    retained: Option<&RetainedDimension<T>>,
    ctx: &'a GithubObservationContext<'_>,
) -> Result<&'a AdapterResult, Observation<T>> {
    let Some(adapter) = ctx.github_adapter else {
        return Err(retain_or_unknown(
            retained,
            ctx.now,
            ctx.stale_budget_secs,
            None,
            UnknownReason::SourceUnavailable {
                detail: text_or_fallback("github adapter unavailable"),
            },
        ));
    };
    if is_poll_interval_only(adapter) {
        return Err(retain_with_coverage(
            retained,
            ctx.now,
            ctx.stale_budget_secs,
            Some(ObservationCoverage::Complete),
            UnknownReason::PartialRead {
                scope: text_or_fallback("github:poll_interval"),
            },
        ));
    }
    if is_rate_limit_skipped(adapter) {
        return Err(retain_or_unknown(
            retained,
            ctx.now,
            ctx.stale_budget_secs,
            Some("github:rate_limit"),
            UnknownReason::PartialRead {
                scope: text_or_fallback("github:rate_limit"),
            },
        ));
    }
    Ok(adapter)
}

pub(super) fn project_ticket(
    id: &WorkItemId,
    retained: &RetainedWorkItemObservations,
    ctx: &GithubObservationContext<'_>,
) -> Observation<ObservedTicket> {
    let adapter = match github_adapter_or_retain(retained.ticket.as_ref(), ctx) {
        Ok(adapter) => adapter,
        Err(observation) => return observation,
    };
    let found = find_github_ticket(adapter, id);
    let mut computed_degraded = None;
    let degraded = effective_degraded(ctx, adapter, &mut computed_degraded);
    let ticket_key = TicketKey::parse(github_ticket_work_key(id)).ok();
    if degraded.covers_repository(Forge::Github, id.repository().id())
        || degraded.covers_ticket_key(
            Tracker::GithubIssues,
            id.ticket().id(),
            found.map(Ticket::key).or(ticket_key.as_ref()),
        )
    {
        return retain_or_unknown(
            retained.ticket.as_ref(),
            ctx.now,
            ctx.stale_budget_secs,
            Some("github:ticket_degraded"),
            UnknownReason::SourceUnavailable {
                detail: text_or_fallback("github ticket scope degraded"),
            },
        );
    }
    if !ctx.include_issues {
        return retain_or_unknown(
            retained.ticket.as_ref(),
            ctx.now,
            ctx.stale_budget_secs,
            Some("github:issues_disabled"),
            UnknownReason::PartialRead {
                scope: text_or_fallback("github:issues_disabled"),
            },
        );
    }
    if !ctx.covers_repository(id.repository().id()) {
        return retain_or_unknown(
            retained.ticket.as_ref(),
            ctx.now,
            ctx.stale_budget_secs,
            Some("github:repo_not_in_scope"),
            UnknownReason::PartialRead {
                scope: text_or_fallback("github:repo_not_in_scope"),
            },
        );
    }
    let Some(ticket) = found else {
        return Observation::fresh(
            ObservedTicket {
                state: TicketState::closed(),
                assigned_to_supervisor: false,
            },
            adapter.collected_at().clone(),
        );
    };
    Observation::fresh(
        ObservedTicket {
            state: ticket.state().clone(),
            assigned_to_supervisor: is_ticket_eligible_for_supervisor(
                ticket,
                id.repository().id(),
                ctx.policy,
            ),
        },
        adapter.collected_at().clone(),
    )
}

pub(super) fn project_pull_request(
    entry: &LifecycleEntry,
    ctx: &GithubObservationContext<'_>,
) -> Observation<ObservedPullRequest> {
    let id = entry.lifecycle.id();
    let retained = &entry.retained;
    let adapter = match github_adapter_or_retain(retained.pull_request.as_ref(), ctx) {
        Ok(adapter) => adapter,
        Err(observation) => return observation,
    };
    let found_ticket = find_github_ticket(adapter, id);
    let mut computed_degraded = None;
    let degraded = effective_degraded(ctx, adapter, &mut computed_degraded);
    let known_pr_degraded = entry
        .lifecycle
        .pull_request()
        .published()
        .is_some_and(|published| degraded.covers_pr(published.key()));
    let degraded_pr = degraded.covers_repository(Forge::Github, id.repository().id())
        || known_pr_degraded
        || found_ticket.is_some_and(|ticket| degraded.covers_ticket_pull_requests(ticket));
    let ticket_pr_unavailable = found_ticket.is_some_and(|ticket| {
        ticket.forge_pull_requests_unavailable()
            || !ticket.scheduling().unresolved_pull_requests.is_empty()
    });
    if degraded_pr || ticket_pr_unavailable {
        return retain_or_unknown(
            retained.pull_request.as_ref(),
            ctx.now,
            ctx.stale_budget_secs,
            Some("github:pull_request_degraded"),
            UnknownReason::PartialRead {
                scope: text_or_fallback("github:pull_request_degraded"),
            },
        );
    }
    if !ctx.covers_repository(id.repository().id()) {
        return retain_or_unknown(
            retained.pull_request.as_ref(),
            ctx.now,
            ctx.stale_budget_secs,
            Some("github:repo_not_in_scope"),
            UnknownReason::PartialRead {
                scope: text_or_fallback("github:repo_not_in_scope"),
            },
        );
    }

    if let Some(pr) = find_matching_pr(adapter, entry, found_ticket) {
        let state = to_observed_pr_state(pr);
        let source_branch = entry
            .lifecycle
            .pull_request()
            .published()
            .and_then(|published| published.source_branch().cloned());
        return Observation::fresh(
            ObservedPullRequest::Present(EpochPullRequest::new(
                pr.key(),
                id.epoch(),
                state,
                source_branch,
            )),
            adapter.collected_at().clone(),
        );
    }

    if found_ticket.is_some_and(|ticket| {
        ticket.has_open_pull_request() || !ticket.scheduling().linked_pull_requests.is_empty()
    }) {
        return Observation::unknown(UnknownReason::PartialRead {
            scope: text_or_fallback("github:linked_pr_unresolved"),
        });
    }
    project_absent_pull_request(entry, adapter.collected_at())
}

fn effective_degraded<'a>(
    ctx: &'a GithubObservationContext<'_>,
    adapter: &AdapterResult,
    computed: &'a mut Option<DegradedScopes>,
) -> &'a DegradedScopes {
    ctx.degraded
        .unwrap_or_else(|| computed.insert(DegradedScopes::from_adapter_result(adapter)))
}

fn project_absent_pull_request(
    entry: &LifecycleEntry,
    collected_at: &agent_supervisor_domain::Timestamp,
) -> Observation<ObservedPullRequest> {
    let epoch = entry.lifecycle.id().epoch();
    match entry.lifecycle.pull_request() {
        PullRequestLifecycle::Open { pr, .. } => Observation::fresh(
            ObservedPullRequest::Present(EpochPullRequest::new(
                pr.key().clone(),
                epoch,
                ObservedPullRequestState::Closed {
                    head_sha: pr.head_sha().clone(),
                    closed_at: collected_at.clone(),
                },
                pr.source_branch().cloned(),
            )),
            collected_at.clone(),
        ),
        PullRequestLifecycle::MergedInEpoch { pr, merged_at } => Observation::fresh(
            ObservedPullRequest::Present(EpochPullRequest::new(
                pr.key().clone(),
                epoch,
                ObservedPullRequestState::Merged {
                    head_sha: pr.head_sha().clone(),
                    merged_at: merged_at.clone(),
                },
                pr.source_branch().cloned(),
            )),
            collected_at.clone(),
        ),
        PullRequestLifecycle::ClosedInEpoch { pr, closed_at } => Observation::fresh(
            ObservedPullRequest::Present(EpochPullRequest::new(
                pr.key().clone(),
                epoch,
                ObservedPullRequestState::Closed {
                    head_sha: pr.head_sha().clone(),
                    closed_at: closed_at.clone(),
                },
                pr.source_branch().cloned(),
            )),
            collected_at.clone(),
        ),
        PullRequestLifecycle::None => {
            Observation::fresh(ObservedPullRequest::None, collected_at.clone())
        }
    }
}

fn is_poll_interval_only(adapter: &AdapterResult) -> bool {
    adapter.adapter() == AdapterId::Github
        && !adapter.partial_errors().is_empty()
        && adapter.partial_errors().iter().all(|err| {
            err.scope() == &PartialErrorScope::Adapter
                && err.code().map(ErrorCode::as_str) == Some(POLL_INTERVAL_CODE)
        })
}

fn find_github_ticket<'a>(adapter: &'a AdapterResult, id: &WorkItemId) -> Option<&'a Ticket> {
    let expected_key = github_ticket_work_key(id);
    adapter.tickets().iter().find(|ticket| {
        ticket.tracker() == Tracker::GithubIssues && ticket.key().as_str() == expected_key
    })
}

fn find_matching_pr<'a>(
    adapter: &'a AdapterResult,
    entry: &LifecycleEntry,
    ticket: Option<&Ticket>,
) -> Option<&'a PullRequest> {
    if let Some(published) = entry.lifecycle.pull_request().published()
        && let Some(pr) = adapter
            .pull_requests()
            .iter()
            .find(|pr| &pr.key() == published.key())
    {
        return Some(pr);
    }
    ticket.and_then(|ticket| find_linked_pull_request(adapter, ticket))
}

fn to_observed_pr_state(pr: &PullRequest) -> ObservedPullRequestState {
    match pr.state() {
        PullRequestState::Open => ObservedPullRequestState::Open {
            is_draft: pr.is_draft(),
            head_sha: pr.head_sha().clone(),
        },
        PullRequestState::Merged => ObservedPullRequestState::Merged {
            head_sha: pr.head_sha().clone(),
            merged_at: pr.updated_at().clone(),
        },
        PullRequestState::Closed => ObservedPullRequestState::Closed {
            head_sha: pr.head_sha().clone(),
            closed_at: pr.updated_at().clone(),
        },
    }
}

fn is_ticket_eligible_for_supervisor(
    ticket: &Ticket,
    repo: &RepositoryId,
    policy: &PlanPolicy,
) -> bool {
    let Some(rule) = policy.repositories.get(repo) else {
        return false;
    };
    if rule.policy == RepositoryPolicy::Observe {
        return false;
    }
    let meta = ticket.scheduling();
    if !meta.complete {
        return false;
    }
    if meta.labels.iter().any(|label| {
        ["no-agent", "needs-design"]
            .iter()
            .any(|tag| label.eq_ignore_ascii_case(tag))
    }) {
        return false;
    }
    if meta
        .dependencies
        .iter()
        .any(|dep| dep.resolution != DependencyResolution::Completed)
    {
        return false;
    }
    let Some(user) = rule.user.as_ref().filter(|u| !u.trim().is_empty()) else {
        return false;
    };
    if meta
        .assignees
        .iter()
        .any(|assignee| !assignee.eq_ignore_ascii_case(user))
    {
        return false;
    }
    let assigned = meta
        .assignees
        .iter()
        .any(|assignee| assignee.eq_ignore_ascii_case(user));
    let authored = meta
        .author
        .as_ref()
        .is_some_and(|author| author.eq_ignore_ascii_case(user));
    assigned || (rule.policy == RepositoryPolicy::Trusted && authored)
}
