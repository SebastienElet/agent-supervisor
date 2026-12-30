mod evidence;
mod publication;

pub(super) use evidence::evidence;
pub(super) use publication::{
    apply_ticket_publication, has_open_linked_pr, ready_cleanup_merged_with_results,
    work_is_published,
};

use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, DegradedScopes, DependencyResolution, Forge, PullRequestKey,
    PullRequestState, RepositoryId,
};

use crate::plan::PlanPolicy;

use super::AdapterSource;
use evidence::{pr_mentions, prerequisite_allows_merge_proof, proves_merge};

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
