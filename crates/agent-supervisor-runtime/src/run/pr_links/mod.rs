mod publication;

pub(super) use publication::{apply_ticket_publication, ready_cleanup_merged, work_is_published};

use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, DegradedScopes, DependencyResolution, ErrorCode, Forge,
    ForgePullRequestEvidence, PartialErrorScope, PullRequestKey, PullRequestState, RepositoryId,
};

use crate::plan::PlanPolicy;

use super::AdapterSource;
use publication::ready_cleanup_merged_with_results;

pub(super) fn merge_targets(
    results: &[AdapterResult],
    previous_state: Option<&agent_supervisor_store::store::MachineState>,
    policy: &PlanPolicy,
    forge: Forge,
) -> BTreeMap<RepositoryId, BTreeSet<String>> {
    let mut targets: BTreeMap<RepositoryId, BTreeSet<String>> = BTreeMap::new();
    for (ticket, dependency) in results
        .iter()
        .filter(|result| matches!(result.adapter(), AdapterId::Linear | AdapterId::Github))
        .flat_map(AdapterResult::tickets)
        .flat_map(|ticket| {
            ticket
                .scheduling()
                .dependencies
                .iter()
                .map(move |dependency| (ticket, dependency))
        })
        .filter(|(_, dependency)| {
            dependency.forge_lookup
                && dependency.resolution == DependencyResolution::Open
                && prerequisite_allows_merge_proof(&dependency.key, results, previous_state)
                    .is_none()
        })
    {
        if let Some((repository, target_forge)) =
            dependency_repository(ticket.key().as_str(), &dependency.key, policy)
            && target_forge == forge
        {
            targets
                .entry(repository)
                .or_default()
                .insert(dependency.key.clone());
        }
    }
    targets
}

pub(super) fn project(
    results: &mut [AdapterResult],
    previous_state: Option<&agent_supervisor_store::store::MachineState>,
    policy: &PlanPolicy,
    sources: &[&dyn AdapterSource],
) {
    let linear_evidence = results
        .iter()
        .find(|result| result.adapter() == AdapterId::Linear)
        .map(|linear| {
            linear
                .tickets()
                .iter()
                .filter_map(|ticket| {
                    evidence(ticket.key().as_str(), results, policy)
                        .map(|evidence| (ticket.key().clone(), evidence))
                })
                .collect::<BTreeMap<_, _>>()
        });
    let mut linear_projected = results
        .iter()
        .find(|result| result.adapter() == AdapterId::Linear)
        .map(|linear| {
            linear
                .tickets()
                .iter()
                .map(|ticket| {
                    let mut linked_open = false;
                    let mut verified_links = Vec::new();
                    for link in &ticket.scheduling().unresolved_pull_requests {
                        if let Some(open) = observe_link(link, results, sources) {
                            linked_open |= open;
                            verified_links.push(link.clone());
                        }
                    }
                    let merged = merged_dependencies(ticket, results, previous_state, policy);
                    (ticket.key().clone(), (linked_open, verified_links, merged))
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let mut github_projected = results
        .iter()
        .find(|result| result.adapter() == AdapterId::Github)
        .map(|github| {
            github
                .tickets()
                .iter()
                .map(|ticket| {
                    (
                        ticket.key().clone(),
                        (
                            false,
                            Vec::new(),
                            merged_dependencies(ticket, results, previous_state, policy),
                        ),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    if let Some(evidence) = linear_evidence
        && let Some(linear) = results
            .iter_mut()
            .find(|result| result.adapter() == AdapterId::Linear)
    {
        linear.set_ticket_forge_pull_request_evidence(&evidence);
        linear.reconcile_ticket_forge_observations(|ticket| {
            linear_projected.remove(ticket.key()).unwrap_or_default()
        });
    }
    if let Some(github) = results
        .iter_mut()
        .find(|result| result.adapter() == AdapterId::Github)
    {
        github.reconcile_ticket_forge_observations(|ticket| {
            github_projected.remove(ticket.key()).unwrap_or_default()
        });
    }
}

fn merged_dependencies(
    ticket: &agent_supervisor_domain::Ticket,
    results: &[AdapterResult],
    previous_state: Option<&agent_supervisor_store::store::MachineState>,
    policy: &PlanPolicy,
) -> Vec<String> {
    ticket
        .scheduling()
        .dependencies
        .iter()
        .filter(|dependency| {
            dependency.forge_lookup
                && dependency.resolution == DependencyResolution::Open
                && proves_merge(
                    ticket.key().as_str(),
                    &dependency.key,
                    results,
                    previous_state,
                    policy,
                )
        })
        .map(|dependency| dependency.key.clone())
        .collect()
}

fn same_repository(left: &RepositoryId, right: &RepositoryId) -> bool {
    left.as_str().eq_ignore_ascii_case(right.as_str())
}

fn observe_link(
    link: &PullRequestKey,
    results: &[AdapterResult],
    sources: &[&dyn AdapterSource],
) -> Option<bool> {
    let snapshot = results
        .iter()
        .find(|result| result.adapter().supports_forge(link.forge()))?;
    if let Some(pr) = snapshot.pull_requests().iter().find(|pr| {
        pr.forge() == link.forge()
            && pr.number() == link.number()
            && same_repository(pr.repository(), link.repository())
    }) {
        return Some(pr.state() == PullRequestState::Open);
    }
    let covered = sources.iter().any(|source| {
        source.adapter_id() == snapshot.adapter()
            && source
                .configured_repositories()
                .iter()
                .any(|repo| same_repository(repo, link.repository()))
    });
    (covered && !DegradedScopes::from_adapter_result(snapshot).covers_pr(link)).then_some(false)
}

fn dependency_repository(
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

fn prerequisite_allows_merge_proof(
    key: &str,
    results: &[AdapterResult],
    previous_state: Option<&agent_supervisor_store::store::MachineState>,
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
                super::personal::has_handled_ticket_revision(previous, std::slice::from_ref(&event))
                    || previous.planning().session_cleanups.values().any(|record| {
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

fn proves_merge(
    work_id: &str,
    key: &str,
    results: &[AdapterResult],
    previous_state: Option<&agent_supervisor_store::store::MachineState>,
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
                pr.forge() == forge
                    && same_repository(pr.repository(), &repository)
                    && pr.state() == PullRequestState::Merged
                    && pr_matches_dependency(pr, key)
            })
}

fn pr_matches_dependency(pr: &agent_supervisor_domain::PullRequest, key: &str) -> bool {
    if pr_mentions(pr, key) {
        return true;
    }
    pr.forge() == Forge::Github
        && key.rsplit_once('#').is_some_and(|(_, number)| {
            let hash = format!("#{number}");
            agent_supervisor_domain::mentions_ticket_key(pr.title().as_str(), &hash)
                || pr.source_branch().is_some_and(|branch| {
                    let branch = branch.as_str();
                    branch.starts_with(&format!("issue-{number}-"))
                        || branch == format!("issue/{number}")
                        || branch.starts_with(&format!("issue/{number}/"))
                })
        })
}

fn pr_mentions(pr: &agent_supervisor_domain::PullRequest, key: &str) -> bool {
    agent_supervisor_domain::mentions_ticket_key(pr.title().as_str(), key)
        || pr.source_branch().is_some_and(|branch| {
            agent_supervisor_domain::mentions_ticket_key(branch.as_str(), key)
        })
}

pub(super) fn evidence(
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
        pr.forge() == forge
            && same_repository(pr.repository(), target)
            && pr.state() == PullRequestState::Open
            && pr_matches_dependency(pr, work_id)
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
            } => {
                *affected == forge
                    && same_repository(repository, target)
                    && !agent_supervisor_domain::is_bitbucket_pr_detail_error(error.code())
                    && error.references_ticket(work_id)
            }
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
