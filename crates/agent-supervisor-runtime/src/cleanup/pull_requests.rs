use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, CommitSha, DegradedScopes, Forge, PullRequest, PullRequestKey,
    PullRequestNumber, PullRequestState,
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

pub(super) struct MergedBranchCandidate<'a> {
    pub key: PullRequestKey,
    pub author: String,
    pub destination_branch: Option<String>,
    pub source_head: CommitSha,
    pub merge_commit: Option<String>,
    pub bitbucket_pr: Option<&'a PullRequest>,
}

pub(super) struct BranchPullRequests<'a> {
    pub exact: Vec<Publication>,
    pub has_open_pr: bool,
    pub merged_candidates: Vec<MergedBranchCandidate<'a>>,
    pub forge_verified: bool,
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
    launch: &WorkspaceLaunch,
    pr_work: Option<&str>,
    head: Option<&CommitSha>,
    reviewed_head: Option<&CommitSha>,
) -> Result<Vec<Publication>, String> {
    Ok(branch_pull_requests(
        state,
        inputs,
        github,
        &PullRequestLookup {
            launch,
            branch: &launch.branch,
            pr_work,
            head,
            reviewed_head,
        },
    )?
    .exact)
}

pub(super) fn branch_pull_requests<'a>(
    state: &'a MachineState,
    inputs: &'a CleanupInputs<'a>,
    github: &dyn CleanupForgePort,
    lookup: &PullRequestLookup<'_>,
) -> Result<BranchPullRequests<'a>, String> {
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter().supports_forge(lookup.launch.forge))
    else {
        return Ok(BranchPullRequests {
            exact: Vec::new(),
            has_open_pr: false,
            merged_candidates: Vec::new(),
            forge_verified: false,
        });
    };
    if lookup.launch.forge == Forge::Github {
        return github_branch_pull_requests(github, lookup);
    }
    Ok(adapter_branch_pull_requests(state, adapter, lookup))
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

fn github_branch_pull_requests<'a>(
    github: &dyn CleanupForgePort,
    lookup: &PullRequestLookup<'_>,
) -> Result<BranchPullRequests<'a>, String> {
    let PullRequestLookup {
        launch,
        branch,
        pr_work,
        head,
        reviewed_head,
    } = *lookup;
    let mut exact = Vec::new();
    let mut has_open_pr = false;
    let mut merged = BTreeMap::new();
    for row in github.list_pull_requests_for_branch(&launch.repository, branch)? {
        let key = PullRequestKey::new(Forge::Github, launch.repository.clone(), row.number);
        let pr = row.pull_request;
        let pr_state = match pr.state.as_str() {
            "OPEN" => PullRequestState::Open,
            "MERGED" => PullRequestState::Merged,
            _ => continue,
        };
        if pr_work.is_some_and(|work| work != key.to_string())
            || pr.is_cross_repository
            || pr.head_ref_name != branch
        {
            continue;
        }
        if pr_state == PullRequestState::Open {
            has_open_pr = true;
        }
        if head_matches(head, reviewed_head, pr_state, &pr.head_ref_oid) {
            exact.push(Publication {
                key: key.clone(),
                state: pr_state,
                draft: pr.is_draft,
                author: pr.author.login.to_string(),
            });
        }
        if pr_state == PullRequestState::Merged {
            merged
                .entry(row.number)
                .or_insert_with(|| MergedBranchCandidate {
                    key,
                    author: pr.author.login.to_string(),
                    destination_branch: pr.base_ref_name,
                    source_head: pr.head_ref_oid,
                    merge_commit: pr.merge_commit.map(|commit| commit.oid.to_string()),
                    bitbucket_pr: None,
                });
        }
    }
    Ok(BranchPullRequests {
        exact,
        has_open_pr,
        merged_candidates: merged.into_values().collect(),
        forge_verified: true,
    })
}

fn adapter_branch_pull_requests<'a>(
    state: &'a MachineState,
    adapter: &'a AdapterResult,
    lookup: &PullRequestLookup<'_>,
) -> BranchPullRequests<'a> {
    let PullRequestLookup {
        launch,
        branch,
        pr_work,
        head,
        reviewed_head,
    } = *lookup;
    let degraded = DegradedScopes::from_adapter_result(adapter);
    let merged_memory = (launch.forge == Forge::Bitbucket)
        .then(|| state.adapter_memory(AdapterId::Bitbucket))
        .flatten()
        .into_iter()
        .flat_map(|memory| &memory.merged_pull_requests);
    let mut seen = BTreeSet::new();
    let mut exact = Vec::new();
    let mut has_open_pr = false;
    let mut merged = BTreeMap::new();
    for pr in adapter.pull_requests().iter().chain(merged_memory) {
        let key = pr.key();
        if pr_work.is_some_and(|work| work != key.to_string())
            || degraded.covers_pr(&key)
            || pr.repository() != &launch.repository
            || pr.forge() != launch.forge
            || pr
                .source_branch()
                .is_none_or(|source| source.as_str() != branch)
            || !matches!(
                pr.state(),
                PullRequestState::Open | PullRequestState::Merged
            )
            || !seen.insert(key.clone())
        {
            continue;
        }
        if pr.state() == PullRequestState::Open {
            has_open_pr = true;
        }
        if head_matches(head, reviewed_head, pr.state(), pr.head_sha()) {
            exact.push(Publication {
                key: key.clone(),
                state: pr.state(),
                draft: pr.is_draft(),
                author: pr.author().to_string(),
            });
        }
        if pr.state() == PullRequestState::Merged {
            merged
                .entry(pr.number())
                .or_insert_with(|| MergedBranchCandidate {
                    key,
                    author: pr.author().to_string(),
                    destination_branch: pr
                        .destination_branch()
                        .map(|branch| branch.as_str().to_owned()),
                    source_head: pr.head_sha().clone(),
                    merge_commit: None,
                    bitbucket_pr: Some(pr),
                });
        }
    }
    BranchPullRequests {
        exact,
        has_open_pr,
        merged_candidates: merged.into_values().collect(),
        forge_verified: !degraded.covers_repository(launch.forge, &launch.repository),
    }
}
