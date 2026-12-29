use agent_supervisor_domain::{
    CommitSha, DegradedScopes, Forge, PullRequestKey, PullRequestNumber, PullRequestState,
};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_store::cleanup::WorkspaceLaunch;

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

pub(super) fn pull_requests(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    pr_work: Option<&str>,
    head: &CommitSha,
    reviewed_head: Option<&CommitSha>,
) -> Result<Vec<Publication>, String> {
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter().supports_forge(launch.forge))
    else {
        return Ok(Vec::new());
    };
    let allowed_key = |key: &PullRequestKey| pr_work.is_none_or(|work| work == key.to_string());
    let head_matches = |state: PullRequestState, pr_head: &CommitSha| {
        pr_head == head
            || (state == PullRequestState::Merged
                && reviewed_head.is_some_and(|reviewed| reviewed == head))
    };
    if launch.forge == Forge::Github {
        return Ok(github
            .list_pull_requests_for_branch(&launch.repository, &launch.branch)?
            .into_iter()
            .filter_map(|row| {
                let key = PullRequestKey::new(Forge::Github, launch.repository.clone(), row.number);
                let pr = row.pull_request;
                let state = match pr.state.as_str() {
                    "OPEN" => PullRequestState::Open,
                    "MERGED" => PullRequestState::Merged,
                    _ => return None,
                };
                let matching = allowed_key(&key)
                    && !pr.is_cross_repository
                    && pr.head_ref_name == launch.branch
                    && head_matches(state, &pr.head_ref_oid);
                matching.then_some(Publication {
                    key,
                    state,
                    draft: pr.is_draft,
                    author: pr.author.login.to_string(),
                })
            })
            .collect());
    }
    let degraded = DegradedScopes::from_adapter_result(adapter);
    Ok(adapter
        .pull_requests()
        .iter()
        .filter_map(|pr| {
            let key = pr.key();
            let matching = allowed_key(&key)
                && !degraded.covers_pr(&key)
                && pr.repository() == &launch.repository
                && pr.forge() == launch.forge
                && pr
                    .source_branch()
                    .is_some_and(|branch| branch.as_str() == launch.branch)
                && [PullRequestState::Open, PullRequestState::Merged].contains(&pr.state())
                && head_matches(pr.state(), pr.head_sha());
            matching.then_some(Publication {
                key,
                state: pr.state(),
                draft: pr.is_draft(),
                author: pr.author().to_string(),
            })
        })
        .collect())
}
