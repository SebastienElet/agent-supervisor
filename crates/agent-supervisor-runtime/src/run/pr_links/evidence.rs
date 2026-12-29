use agent_supervisor_domain::{
    AdapterId, AdapterResult, ErrorCode, Forge, ForgePullRequestEvidence, PartialErrorScope,
    PullRequest, PullRequestState, RepositoryId,
};
use agent_supervisor_store::store::MachineState;

use crate::plan::PlanPolicy;

use super::{publication::ready_cleanup_merged_with_results, same_repository};

pub(super) fn dependency_repository(
    work_id: &str,
    prerequisite: &str,
    policy: &PlanPolicy,
) -> Option<(RepositoryId, Forge)> {
    if let Some((repo_raw, number)) = prerequisite.rsplit_once('#')
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(repo) = RepositoryId::parse(repo_raw)
    {
        let forge = policy
            .repository_forges
            .get(&repo)
            .copied()
            .unwrap_or(Forge::Github);
        return matches!(forge, Forge::Github | Forge::Bitbucket).then_some((repo, forge));
    }
    let repository = policy.linear_target(prerequisite).or_else(|| {
        let (team, _) = work_id.rsplit_once('-')?;
        let (prerequisite_team, _) = prerequisite.rsplit_once('-')?;
        if team == prerequisite_team && !policy.linear_targets.contains_key(prerequisite) {
            return policy.linear_target(work_id);
        }
        None
    })?;
    let forge = *policy.repository_forges.get(repository)?;
    matches!(forge, Forge::Bitbucket | Forge::Github).then_some((repository.clone(), forge))
}

pub(super) fn prerequisite_allows_merge_proof(
    key: &str,
    results: &[AdapterResult],
    previous_state: Option<&MachineState>,
) -> Option<bool> {
    let prerequisite = results
        .iter()
        .flat_map(AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == key)?;
    if prerequisite.has_open_pull_request() {
        return Some(false);
    }
    match prerequisite.state().as_str() {
        "done" | "completed" | "closed" => Some(true),
        "in_review" => None,
        _ if prerequisite.state().is_open_for_work() => {
            let delivered = previous_state.is_some_and(|previous| {
                let event = prerequisite.event_id();
                super::super::personal::has_handled_ticket_revision(
                    previous,
                    std::slice::from_ref(&event),
                ) || previous.planning().session_cleanups.values().any(|record| {
                    record.work_id == key
                        && record.blocks_ticket_start()
                        && (!record.requires_publication_check()
                            || ready_cleanup_merged_with_results(previous, results, record))
                })
            });
            (!delivered).then_some(false)
        }
        _ => Some(false),
    }
}

pub(super) fn proves_merge(
    work_id: &str,
    key: &str,
    results: &[AdapterResult],
    previous_state: Option<&MachineState>,
    policy: &PlanPolicy,
) -> bool {
    if let Some(resolved) = prerequisite_allows_merge_proof(key, results, previous_state) {
        return resolved;
    }
    let Some((repository, forge)) = dependency_repository(work_id, key, policy) else {
        return false;
    };
    let Some(snapshot) = results
        .iter()
        .find(|result| result.adapter().supports_forge(forge))
    else {
        return false;
    };
    let open_prerequisite_delivered = results
        .iter()
        .flat_map(AdapterResult::tickets)
        .any(|ticket| ticket.key().as_str() == key && ticket.state().is_open_for_work());
    let cached_merges = previous_state
        .filter(|_| open_prerequisite_delivered && forge == Forge::Bitbucket)
        .and_then(|state| state.adapter_memory(AdapterId::Bitbucket))
        .into_iter()
        .flat_map(|memory| &memory.merged_pull_requests);
    evidence_in_snapshot(key, &repository, forge, snapshot).is_none()
        && snapshot
            .pull_requests()
            .iter()
            .chain(cached_merges)
            .any(|pr| {
                [
                    pr.forge() == forge,
                    same_repository(pr.repository(), &repository),
                    pr.state() == PullRequestState::Merged,
                    pr_matches_dependency(pr, key),
                ]
                .into_iter()
                .all(std::convert::identity)
            })
}

fn pr_matches_dependency(pr: &PullRequest, key: &str) -> bool {
    pr_mentions(pr, key)
        || (pr.forge() == Forge::Github
            && agent_supervisor_domain::pr_matches_github_issue(pr, key))
}

pub(super) fn pr_mentions(pr: &PullRequest, key: &str) -> bool {
    agent_supervisor_domain::mentions_ticket_key(pr.title().as_str(), key)
        || pr.source_branch().is_some_and(|branch| {
            agent_supervisor_domain::mentions_ticket_key(branch.as_str(), key)
        })
}

pub(in crate::run) fn evidence(
    work_id: &str,
    results: &[AdapterResult],
    policy: &PlanPolicy,
) -> Option<ForgePullRequestEvidence> {
    let target = policy.linear_target(work_id)?;
    let forge = *policy.repository_forges.get(target)?;
    let snapshot = results
        .iter()
        .find(|result| result.adapter().supports_forge(forge))?;
    evidence_in_snapshot(work_id, target, forge, snapshot)
}

fn evidence_in_snapshot(
    work_id: &str,
    target: &RepositoryId,
    forge: Forge,
    snapshot: &AdapterResult,
) -> Option<ForgePullRequestEvidence> {
    if snapshot.pull_requests().iter().any(|pr| {
        [
            pr.forge() == forge,
            same_repository(pr.repository(), target),
            pr.state() == PullRequestState::Open,
            pr_matches_dependency(pr, work_id),
        ]
        .into_iter()
        .all(std::convert::identity)
    }) {
        return Some(ForgePullRequestEvidence::Open);
    }
    snapshot
        .degrading_partial_errors()
        .any(|error| match error.scope() {
            PartialErrorScope::PullRequest {
                forge: affected,
                repository,
                ..
            } => [
                *affected == forge,
                same_repository(repository, target),
                !agent_supervisor_domain::is_bitbucket_pr_detail_error(error.code()),
                error.references_ticket(work_id),
            ]
            .into_iter()
            .all(std::convert::identity),
            PartialErrorScope::Repository {
                forge: affected,
                repository,
            } => *affected == forge && same_repository(repository, target),
            PartialErrorScope::GithubPullRequests { repository } => {
                forge == Forge::Github && same_repository(repository, target)
            }
            PartialErrorScope::Adapter => !matches!(
                error.code().map(ErrorCode::as_str),
                Some(
                    agent_supervisor_domain::GRAPHQL_ISSUES_PARTIAL_CODE
                        | agent_supervisor_domain::GRAPHQL_ISSUES_TRUNCATED_CODE
                )
            ),
            PartialErrorScope::Ticket { .. }
            | PartialErrorScope::GithubIssues { .. }
            | PartialErrorScope::HerdrWorkspace { .. } => false,
        })
        .then_some(ForgePullRequestEvidence::Unavailable)
}
