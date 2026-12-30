use std::{collections::BTreeSet, path::Path};

use agent_supervisor_domain::{AdapterId, CommitSha, Forge, PullRequestKey};
use agent_supervisor_process::git::SquashMergeEvidence;
use agent_supervisor_store::cleanup::WorkspaceLaunch;

use super::{
    CleanupInputs, CleanupPorts, decisions::CompletionDecisions,
    pull_requests::MergedBranchCandidate,
};

#[expect(
    clippy::too_many_arguments,
    reason = "merged branch verification joins forge candidates, worktree cleanliness, exclusions and git proof"
)]
pub(super) fn verify_merged_branch(
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    launch: &WorkspaceLaunch,
    expected_author: &str,
    candidates: &[MergedBranchCandidate<'_>],
    decisions: &CompletionDecisions<'_>,
    ignored: &BTreeSet<String>,
    (checkout, head): (&Path, &CommitSha),
    keys: &mut BTreeSet<String>,
) -> Result<Option<PullRequestKey>, String> {
    if candidates.is_empty() || !matches!(launch.forge, Forge::Bitbucket | Forge::Github) {
        return Ok(None);
    }
    if ports.git.head(checkout)? != *head {
        return Err("checkout_head_changed".to_owned());
    }
    if !ports.git.is_worktree_clean(checkout)? {
        return Err("dirty_worktree".to_owned());
    }
    if candidates.len() > 1 {
        return Err("squash_merge_ambiguous".to_owned());
    }
    let Some(candidate) = candidates.first() else {
        return Ok(None);
    };
    let destination = candidate
        .destination_branch
        .as_deref()
        .filter(|branch| !branch.trim().is_empty())
        .ok_or("squash_destination_unverified")?;
    let key = &candidate.key;
    let candidate_keys = BTreeSet::from([key.to_string(), format!("pr:{key}")]);
    decisions.check_exclusions(&candidate_keys, ignored)?;
    if !candidate.author.eq_ignore_ascii_case(expected_author) {
        return Err("pull_request_owned_by_someone_else".to_owned());
    }
    let merge_hash = match launch.forge {
        Forge::Github => candidate.merge_commit.clone(),
        Forge::Bitbucket => candidate.bitbucket_pr.and_then(|pr| {
            inputs
                .sources
                .iter()
                .find(|source| source.adapter_id() == AdapterId::Bitbucket)
                .and_then(|source| source.cleanup_squash_commit(pr))
        }),
        Forge::Gitlab => None,
    }
    .ok_or("squash_merge_unverified")?;
    ports.git.verify_squash_publication(
        checkout,
        head,
        SquashMergeEvidence {
            destination,
            merge_hash: &merge_hash,
            source_head: &candidate.source_head,
        },
    )?;
    keys.extend(candidate_keys);
    Ok(Some(key.clone()))
}
