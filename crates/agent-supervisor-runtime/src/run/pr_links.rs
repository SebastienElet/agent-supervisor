use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, DegradedScopes, DependencyResolution, ErrorCode, Forge,
    ForgePullRequestEvidence, PartialErrorScope, PullRequestKey, PullRequestState, RepositoryId,
};

use crate::plan::PlanPolicy;

use super::AdapterSource;

pub(super) fn merge_targets(
    results: &[AdapterResult],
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
            dependency.forge_lookup && dependency.resolution == DependencyResolution::Open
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
                    let merged = merged_dependencies(ticket, results, policy);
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
                            merged_dependencies(ticket, results, policy),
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
    policy: &PlanPolicy,
) -> Vec<String> {
    ticket
        .scheduling()
        .dependencies
        .iter()
        .filter(|dependency| {
            dependency.forge_lookup
                && dependency.resolution == DependencyResolution::Open
                && proves_merge(ticket.key().as_str(), &dependency.key, results, policy)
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

fn proves_merge(work_id: &str, key: &str, results: &[AdapterResult], policy: &PlanPolicy) -> bool {
    let Some((repository, forge)) = dependency_repository(work_id, key, policy) else {
        return false;
    };
    let Some(snapshot) = results
        .iter()
        .find(|result| result.adapter().supports_forge(forge))
    else {
        return false;
    };
    evidence_in_snapshot(key, &repository, forge, snapshot).is_none()
        && snapshot.pull_requests().iter().any(|pr| {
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

pub(super) fn work_is_published(
    state: &agent_supervisor_store::store::MachineState,
    work: &str,
    policy: &PlanPolicy,
) -> bool {
    let ticket = state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == work);
    let check_historical_publication = state
        .planning()
        .session_cleanups
        .values()
        .any(|record| record.work_id == work && record.requires_publication_check());
    if ticket.is_some_and(|ticket| {
        ticket.has_open_pull_request()
            || check_historical_publication
                && ticket.tracker() == agent_supervisor_domain::Tracker::GithubIssues
                && !ticket.scheduling().linked_pull_requests.is_empty()
            || matches!(
                ticket.state().as_str(),
                "done" | "completed" | "closed" | "in_review"
            )
    }) {
        return true;
    }
    let known_linear_merges = ticket
        .filter(|ticket| ticket.tracker() == agent_supervisor_domain::Tracker::Linear)
        .and_then(|_| state.adapter_memory(AdapterId::Bitbucket))
        .into_iter()
        .flat_map(|memory| &memory.merged_pull_requests);
    let repo = super::parse_work_repository(work);
    state
        .adapters()
        .values()
        .flat_map(AdapterResult::pull_requests)
        .chain(known_linear_merges)
        .any(|pr| {
            if !matches!(
                pr.state(),
                PullRequestState::Open | PullRequestState::Merged
            ) {
                return false;
            }
            let key = pr.key().to_string();
            work.strip_prefix("pr:").unwrap_or(work) == key
                || ticket
                    .is_some_and(|ticket| ticket.scheduling().linked_pull_requests.contains(&key))
                || state.planning().session_cleanups.values().any(|record| {
                    record.work_id == work
                        && record.launch.as_ref().is_some_and(|launch| {
                            launch.forge == pr.forge()
                                && same_repository(&launch.repository, pr.repository())
                                && (pr
                                    .source_branch()
                                    .is_some_and(|branch| branch.as_str() == launch.branch)
                                    || pr.state() == PullRequestState::Merged
                                        && ticket.is_some_and(|ticket| {
                                            ticket.tracker()
                                                == agent_supervisor_domain::Tracker::Linear
                                        })
                                        && pr_mentions(pr, work))
                        })
                })
                || policy.linear_target(work).is_some_and(|target| {
                    policy.repository_forges.get(target) == Some(&pr.forge())
                        && same_repository(target, pr.repository())
                        && pr_mentions(pr, work)
                })
                || repo.as_ref().is_some_and(|repo| {
                    pr.forge() == Forge::Github
                        && same_repository(repo, pr.repository())
                        && work.rsplit_once('#').is_some_and(|(_, number)| {
                            pr.source_branch().is_some_and(|branch| {
                                let branch = branch.as_str();
                                branch.starts_with(&format!("issue-{number}-"))
                                    || branch == format!("issue/{number}")
                                    || branch.starts_with(&format!("issue/{number}/"))
                            })
                        })
                })
        })
}

pub(super) fn apply_ticket_publication(
    candidate: &mut agent_supervisor_planning::Candidate,
    state: &agent_supervisor_store::store::MachineState,
    policy: &PlanPolicy,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) {
    let work = &candidate.work_id;
    candidate.linked_pr |= work_is_published(state, work, policy);
    candidate.available &= !state.planning().session_cleanups.values().any(|record| {
        &record.work_id == work
            && record.requires_publication_check()
            && record.launch.as_ref().is_some_and(|launch| {
                refreshed
                    .iter()
                    .find(|(adapter, _)| adapter.supports_forge(launch.forge))
                    .is_none_or(|(adapter, scopes)| {
                        scopes.covers_repository(launch.forge, &launch.repository)
                            || state.adapter(*adapter).is_some_and(|result| {
                                result.degrading_partial_errors().any(|error| {
                                    matches!(error.scope(),
                                        PartialErrorScope::PullRequest { forge, repository, number }
                                            if *forge == launch.forge
                                                && same_repository(repository, &launch.repository)
                                                && scopes.covers_pr(&PullRequestKey::new(*forge, repository.clone(), *number))
                                    )
                                })
                            })
                    })
            })
    });
}
