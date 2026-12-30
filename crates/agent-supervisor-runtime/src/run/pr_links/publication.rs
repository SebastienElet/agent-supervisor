use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, DegradedScopes, Forge, PullRequestState, RepositoryId,
};

use crate::plan::PlanPolicy;

use super::{pr_mentions, same_repository};

fn find_state_ticket<'a>(
    state: &'a agent_supervisor_store::store::MachineState,
    work: &str,
) -> Option<&'a agent_supervisor_domain::Ticket> {
    state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == work)
}

fn known_linear_merges<'a>(
    state: &'a agent_supervisor_store::store::MachineState,
    ticket: Option<&agent_supervisor_domain::Ticket>,
) -> impl Iterator<Item = &'a agent_supervisor_domain::PullRequest> {
    ticket
        .filter(|ticket| ticket.tracker() == agent_supervisor_domain::Tracker::Linear)
        .and_then(|_| state.adapter_memory(AdapterId::Bitbucket))
        .into_iter()
        .flat_map(|memory| &memory.merged_pull_requests)
}

fn pr_covers_work(
    state: &agent_supervisor_store::store::MachineState,
    ticket: Option<&agent_supervisor_domain::Ticket>,
    work: &str,
    repo: Option<&RepositoryId>,
    policy: &PlanPolicy,
    pr: &agent_supervisor_domain::PullRequest,
    include_merged_linear_launch: bool,
) -> bool {
    let key = pr.key().to_string();
    work.strip_prefix("pr:").unwrap_or(work) == key
        || ticket.is_some_and(|ticket| ticket.scheduling().linked_pull_requests.contains(&key))
        || state.planning().session_cleanups.values().any(|record| {
            record.work_id == work
                && record.launch.as_ref().is_some_and(|launch| {
                    launch.forge == pr.forge()
                        && same_repository(&launch.repository, pr.repository())
                        && (pr
                            .source_branch()
                            .is_some_and(|branch| branch.as_str() == launch.branch)
                            || include_merged_linear_launch
                                && pr.state() == PullRequestState::Merged
                                && ticket.is_some_and(|ticket| {
                                    ticket.tracker() == agent_supervisor_domain::Tracker::Linear
                                })
                                && pr_mentions(pr, work))
                })
        })
        || policy.linear_target(work).is_some_and(|target| {
            policy.repository_forges.get(target) == Some(&pr.forge())
                && same_repository(target, pr.repository())
                && pr_mentions(pr, work)
        })
        || repo.is_some_and(|repo| {
            pr.forge() == Forge::Github
                && same_repository(repo, pr.repository())
                && pr.source_branch().is_some_and(|branch| {
                    agent_supervisor_domain::branch_matches_github_issue(branch.as_str(), work)
                })
        })
}

pub(in crate::run) fn has_open_linked_pr(
    state: &agent_supervisor_store::store::MachineState,
    work: &str,
    policy: &PlanPolicy,
) -> bool {
    let ticket = find_state_ticket(state, work);
    if ticket.is_some_and(agent_supervisor_domain::Ticket::has_open_pull_request) {
        return true;
    }
    let repo = crate::run::parse_work_repository(work);
    state
        .adapters()
        .values()
        .flat_map(AdapterResult::pull_requests)
        .any(|pr| {
            pr.state() == PullRequestState::Open
                && pr_covers_work(state, ticket, work, repo.as_ref(), policy, pr, false)
        })
}

pub(in crate::run) fn work_is_published(
    state: &agent_supervisor_store::store::MachineState,
    work: &str,
    policy: &PlanPolicy,
) -> bool {
    let ticket = find_state_ticket(state, work);
    if ticket.is_some_and(|ticket| {
        ticket.has_open_pull_request()
            || matches!(
                ticket.state().as_str(),
                "done" | "completed" | "closed" | "in_review"
            )
    }) {
        return true;
    }
    let repo = crate::run::parse_work_repository(work);
    state
        .adapters()
        .values()
        .flat_map(AdapterResult::pull_requests)
        .chain(known_linear_merges(state, ticket))
        .any(|pr| {
            matches!(
                pr.state(),
                PullRequestState::Open | PullRequestState::Merged
            ) && pr_covers_work(state, ticket, work, repo.as_ref(), policy, pr, true)
        })
}

pub(in crate::run) fn apply_ticket_publication(
    candidate: &mut agent_supervisor_planning::Candidate,
    state: &agent_supervisor_store::store::MachineState,
    policy: &PlanPolicy,
    _refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) {
    let work = &candidate.work_id;
    candidate.linked_pr |= has_open_linked_pr(state, work, policy);
}
