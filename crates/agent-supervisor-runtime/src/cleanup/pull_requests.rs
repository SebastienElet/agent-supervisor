use agent_supervisor_domain::{CommitSha, DegradedScopes, Forge, PullRequestKey, PullRequestState};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_store::cleanup::WorkspaceLaunch;

use super::CleanupInputs;

pub(super) struct Publication {
    pub key: PullRequestKey,
    pub state: PullRequestState,
    pub draft: bool,
    pub author: String,
}

pub(super) struct BitbucketSquashCandidate {
    pub key: PullRequestKey,
    pub author: String,
    pub destination_branch: Option<String>,
    pub merge_commit_sha: Option<CommitSha>,
    pub degraded: bool,
}

pub(super) struct PullRequestLookup {
    pub matched: Vec<Publication>,
    pub bitbucket_squash_candidates: Vec<BitbucketSquashCandidate>,
    pub bitbucket_unavailable: bool,
}

pub(super) fn pull_requests(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    pr_work: Option<&str>,
    head: &CommitSha,
    reviewed_head: Option<&CommitSha>,
) -> Result<PullRequestLookup, String> {
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter().supports_forge(launch.forge))
    else {
        return Ok(PullRequestLookup {
            matched: Vec::new(),
            bitbucket_squash_candidates: Vec::new(),
            bitbucket_unavailable: launch.forge == Forge::Bitbucket,
        });
    };
    let allowed_key = |key: &PullRequestKey| pr_work.is_none_or(|work| work == key.to_string());
    let head_matches = |state: PullRequestState, pr_head: &CommitSha| {
        pr_head == head
            || (state == PullRequestState::Merged
                && reviewed_head.is_some_and(|reviewed| reviewed == head))
    };
    if launch.forge == Forge::Github {
        let matched = github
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
            .collect();
        return Ok(PullRequestLookup {
            matched,
            bitbucket_squash_candidates: Vec::new(),
            bitbucket_unavailable: false,
        });
    }
    let degraded = DegradedScopes::from_adapter_result(adapter);
    if launch.forge == Forge::Bitbucket
        && degraded.covers_repository(Forge::Bitbucket, &launch.repository)
    {
        return Ok(PullRequestLookup {
            matched: Vec::new(),
            bitbucket_squash_candidates: Vec::new(),
            bitbucket_unavailable: true,
        });
    }
    let mut matched = Vec::new();
    let mut bitbucket_squash_candidates = Vec::new();
    for pr in adapter.pull_requests() {
        let key = pr.key();
        let same_branch = allowed_key(&key)
            && pr
                .repository()
                .as_str()
                .eq_ignore_ascii_case(launch.repository.as_str())
            && pr.forge() == launch.forge
            && pr
                .source_branch()
                .is_some_and(|branch| branch.as_str() == launch.branch)
            && [PullRequestState::Open, PullRequestState::Merged].contains(&pr.state());
        if !same_branch {
            continue;
        }
        let pr_degraded = degraded.covers_pr(&key);
        if !pr_degraded && head_matches(pr.state(), pr.head_sha()) {
            matched.push(Publication {
                key,
                state: pr.state(),
                draft: pr.is_draft(),
                author: pr.author().to_string(),
            });
        } else if launch.forge == Forge::Bitbucket && pr.state() == PullRequestState::Merged {
            bitbucket_squash_candidates.push(BitbucketSquashCandidate {
                key,
                author: pr.author().to_string(),
                destination_branch: pr
                    .destination_branch()
                    .map(|branch| branch.as_str().to_owned()),
                merge_commit_sha: pr.merge_commit_sha().cloned(),
                degraded: pr_degraded,
            });
        }
    }
    Ok(PullRequestLookup {
        matched,
        bitbucket_squash_candidates,
        bitbucket_unavailable: false,
    })
}
