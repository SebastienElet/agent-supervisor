use std::collections::BTreeSet;

use agent_supervisor_domain::{
    AdapterId, CommitSha, DegradedScopes, Forge, PullRequestKey, PullRequestNumber,
    PullRequestState,
};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_store::{cleanup::WorkspaceLaunch, store::MachineState};

use super::CleanupInputs;

pub(super) struct Publication {
    pub key: PullRequestKey,
    pub state: PullRequestState,
    pub draft: bool,
    pub author: String,
}

pub(super) fn github_open_pr_matches_branch(
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    number: PullRequestNumber,
) -> Result<bool, String> {
    Ok(github
        .list_pull_requests_for_branch(&launch.repository, &launch.branch)?
        .into_iter()
        .any(|row| {
            row.number == number
                && row.pull_request.state == "OPEN"
                && !row.pull_request.is_cross_repository
                && row.pull_request.head_ref_name == launch.branch
        }))
}

pub(super) fn open_reviewed_pr_matches_branch(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    review_pr: &PullRequestKey,
) -> Result<bool, String> {
    if launch.forge == Forge::Github {
        return github_open_pr_matches_branch(github, launch, review_pr.number());
    }
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter().supports_forge(launch.forge))
    else {
        return Ok(false);
    };
    let degraded = DegradedScopes::from_adapter_result(adapter);
    if degraded.covers_pr(review_pr) {
        return Ok(false);
    }
    Ok(adapter.pull_requests().iter().any(|pr| {
        pr.key() == *review_pr
            && pr.state() == PullRequestState::Open
            && pr.repository() == &launch.repository
            && pr.forge() == launch.forge
            && pr
                .source_branch()
                .is_some_and(|branch| branch.as_str() == launch.branch)
    }))
}

pub(super) struct PullRequestLookup<'a> {
    pub launch: &'a WorkspaceLaunch,
    pub branch: &'a str,
    pub pr_work: Option<&'a str>,
    pub head: Option<&'a CommitSha>,
    pub reviewed_head: Option<&'a CommitSha>,
}

pub(super) fn pull_requests(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    lookup: &PullRequestLookup<'_>,
) -> Result<Vec<Publication>, String> {
    let PullRequestLookup {
        launch,
        branch,
        pr_work,
        head,
        reviewed_head,
    } = *lookup;
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter().supports_forge(launch.forge))
    else {
        return Ok(Vec::new());
    };
    let allowed_key = |key: &PullRequestKey| pr_work.is_none_or(|work| work == key.to_string());
    let head_matches = |pr_state: PullRequestState, pr_head: &CommitSha| {
        head.map_or_else(
            || {
                pr_state == PullRequestState::Merged
                    || reviewed_head.is_none_or(|reviewed| pr_head == reviewed)
            },
            |head| {
                pr_head == head
                    || (pr_state == PullRequestState::Merged
                        && reviewed_head.is_some_and(|reviewed| reviewed == head))
            },
        )
    };
    if launch.forge == Forge::Github {
        return Ok(github
            .list_pull_requests_for_branch(&launch.repository, branch)?
            .into_iter()
            .filter_map(|row| {
                let key = PullRequestKey::new(Forge::Github, launch.repository.clone(), row.number);
                let pr = row.pull_request;
                let pr_state = match pr.state.as_str() {
                    "OPEN" => PullRequestState::Open,
                    "MERGED" => PullRequestState::Merged,
                    _ => return None,
                };
                let matching = allowed_key(&key)
                    && !pr.is_cross_repository
                    && pr.head_ref_name == branch
                    && head_matches(pr_state, &pr.head_ref_oid);
                matching.then_some(Publication {
                    key,
                    state: pr_state,
                    draft: pr.is_draft,
                    author: pr.author.login.to_string(),
                })
            })
            .collect());
    }
    let degraded = DegradedScopes::from_adapter_result(adapter);
    let merged_memory = (head.is_none() && launch.forge == Forge::Bitbucket)
        .then(|| state.adapter_memory(AdapterId::Bitbucket))
        .flatten()
        .into_iter()
        .flat_map(|memory| &memory.merged_pull_requests);
    let mut seen = BTreeSet::new();
    Ok(adapter
        .pull_requests()
        .iter()
        .chain(merged_memory)
        .filter_map(|pr| {
            let key = pr.key();
            let matching = allowed_key(&key)
                && !degraded.covers_pr(&key)
                && pr.repository() == &launch.repository
                && pr.forge() == launch.forge
                && pr
                    .source_branch()
                    .is_some_and(|source| source.as_str() == branch)
                && [PullRequestState::Open, PullRequestState::Merged].contains(&pr.state())
                && head_matches(pr.state(), pr.head_sha())
                && seen.insert(key.clone());
            matching.then_some(Publication {
                key,
                state: pr.state(),
                draft: pr.is_draft(),
                author: pr.author().to_string(),
            })
        })
        .collect())
}
