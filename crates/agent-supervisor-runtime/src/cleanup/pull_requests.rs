use std::collections::BTreeSet;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, CommitSha, DegradedScopes, Forge, PullRequestKey, PullRequestNumber,
    PullRequestState,
};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_store::{cleanup::WorkspaceLaunch, store::MachineState};

use super::CleanupInputs;

pub(super) struct Publication {
    pub key: PullRequestKey,
    pub state: PullRequestState,
    pub draft: bool,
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
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    pr_work: Option<&str>,
    head: Option<&CommitSha>,
    reviewed_head: Option<&CommitSha>,
) -> Result<Vec<Publication>, String> {
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter().supports_forge(launch.forge))
    else {
        return Ok(Vec::new());
    };
    if launch.forge == Forge::Github {
        return github_pull_requests(github, launch, pr_work, head, reviewed_head);
    }
    Ok(adapter_pull_requests(
        state,
        adapter,
        launch,
        pr_work,
        head,
        reviewed_head,
    ))
}

fn head_matches(
    head: Option<&CommitSha>,
    reviewed_head: Option<&CommitSha>,
    pr_state: PullRequestState,
    pr_head: &CommitSha,
) -> bool {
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
}

fn github_pull_requests(
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    pr_work: Option<&str>,
    head: Option<&CommitSha>,
    reviewed_head: Option<&CommitSha>,
) -> Result<Vec<Publication>, String> {
    let mut exact = Vec::new();
    for row in github.list_pull_requests_for_branch(&launch.repository, &launch.branch)? {
        let key = PullRequestKey::new(Forge::Github, launch.repository.clone(), row.number);
        let pr = row.pull_request;
        let pr_state = match pr.state.as_str() {
            "OPEN" => PullRequestState::Open,
            "MERGED" => PullRequestState::Merged,
            _ => continue,
        };
        if pr_work.is_some_and(|work| work != key.to_string())
            || pr.is_cross_repository
            || pr.head_ref_name != launch.branch
        {
            continue;
        }
        if head_matches(head, reviewed_head, pr_state, &pr.head_ref_oid) {
            exact.push(Publication {
                key,
                state: pr_state,
                draft: pr.is_draft,
            });
        }
    }
    Ok(exact)
}

fn adapter_pull_requests(
    state: &MachineState,
    adapter: &AdapterResult,
    launch: &WorkspaceLaunch,
    pr_work: Option<&str>,
    head: Option<&CommitSha>,
    reviewed_head: Option<&CommitSha>,
) -> Vec<Publication> {
    let degraded = DegradedScopes::from_adapter_result(adapter);
    let merged_memory = (launch.forge == Forge::Bitbucket)
        .then(|| state.adapter_memory(AdapterId::Bitbucket))
        .flatten()
        .into_iter()
        .flat_map(|memory| &memory.merged_pull_requests);
    let mut seen = BTreeSet::new();
    let mut exact = Vec::new();
    for pr in adapter.pull_requests().iter().chain(merged_memory) {
        let key = pr.key();
        if pr_work.is_some_and(|work| work != key.to_string())
            || degraded.covers_pr(&key)
            || pr.repository() != &launch.repository
            || pr.forge() != launch.forge
            || pr
                .source_branch()
                .is_none_or(|source| source.as_str() != launch.branch)
            || !matches!(
                pr.state(),
                PullRequestState::Open | PullRequestState::Merged
            )
            || !seen.insert(key.clone())
        {
            continue;
        }
        if head_matches(head, reviewed_head, pr.state(), pr.head_sha()) {
            exact.push(Publication {
                key,
                state: pr.state(),
                draft: pr.is_draft(),
            });
        }
    }
    exact
}
