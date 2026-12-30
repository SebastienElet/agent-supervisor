use agent_supervisor_collect::bitbucket::{BitbucketEdition, BitbucketError, BktTransport};
use agent_supervisor_domain::{
    CommitSha, Forge, PullRequest, PullRequestKey, PullRequestNumber, RepositoryId,
};
use agent_supervisor_forge::dispatch::{ReviewVerdict, bitbucket_comments_page_verdict};

use super::CleanupMergedPullRequest;
use crate::run::RunError;

pub(super) fn cleanup_squash_commit<T: BktTransport>(
    edition: BitbucketEdition,
    transport: &T,
    pull_request: &PullRequest,
) -> Option<String> {
    if edition != BitbucketEdition::Cloud {
        return None;
    }
    let repository = pull_request.repository();
    let number = pull_request.number().get();
    let response = transport
        .get(&format!("/repositories/{repository}/pullrequests/{number}"))
        .ok()?;
    let value: serde_json::Value = serde_json::from_str(&response).ok()?;
    let text = |pointer| value.pointer(pointer).and_then(serde_json::Value::as_str);
    let same_repository =
        |pointer| text(pointer).is_some_and(|name| name.eq_ignore_ascii_case(repository.as_str()));
    if value.get("id").and_then(serde_json::Value::as_u64) != Some(number)
        || text("/state") != Some("MERGED")
        || !same_repository("/source/repository/full_name")
        || !same_repository("/destination/repository/full_name")
        || text("/source/branch/name")? != pull_request.source_branch()?.as_str()
        || text("/destination/branch/name")? != pull_request.destination_branch()?.as_str()
        || !text("/author/uuid")?.eq_ignore_ascii_case(pull_request.author().as_str())
        || !commit_hash_matches(pull_request.head_sha(), text("/source/commit/hash")?)
    {
        return None;
    }
    let hash = text("/merge_commit/hash")?;
    (CommitSha::is_abbreviated(hash) || CommitSha::parse(hash).is_ok()).then(|| hash.to_owned())
}

pub(super) fn cleanup_merged_pull_requests<T: BktTransport>(
    edition: BitbucketEdition,
    transport: &T,
    repository: &RepositoryId,
) -> Result<Vec<CleanupMergedPullRequest>, RunError> {
    if edition != BitbucketEdition::Cloud {
        return Ok(Vec::new());
    }
    let invalid = || {
        BitbucketError::InvalidResponse(
            "invalid Bitbucket merged pull requests response".to_owned(),
        )
    };
    let response = transport
        .get(&format!(
            "/repositories/{repository}/pullrequests?state=MERGED&pagelen=25&sort=-updated_on"
        ))
        .map_err(RunError::Bitbucket)?;
    let value: serde_json::Value =
        serde_json::from_str(&response).map_err(|_| RunError::Bitbucket(invalid()))?;
    let rows = value
        .get("values")
        .and_then(serde_json::Value::as_array)
        .filter(|rows| rows.len() <= 25)
        .ok_or_else(|| RunError::Bitbucket(invalid()))?;
    let mut merged = Vec::new();
    for row in rows {
        if let Some(entry) = parse_bitbucket_merged_pr(repository, row) {
            merged.push(entry);
        }
    }
    Ok(merged)
}

pub(super) fn cleanup_review_verdict_published<T: BktTransport>(
    edition: BitbucketEdition,
    transport: &T,
    pr: &PullRequestKey,
    head: &CommitSha,
    reviewers: &[&str],
) -> Result<bool, RunError> {
    if edition != BitbucketEdition::Cloud {
        return Ok(false);
    }
    let invalid = |msg: String| RunError::Bitbucket(BitbucketError::InvalidResponse(msg));
    let root = format!("/repositories/{}", pr.repository());
    for (path, commit_comment) in [
        (
            format!("{root}/pullrequests/{}/comments", pr.number()),
            false,
        ),
        (format!("{root}/commit/{head}/comments"), true),
    ] {
        let mut next = format!("{path}?pagelen=100");
        for page_index in 0..20 {
            let raw = transport.get(&next).map_err(RunError::Bitbucket)?;
            let page: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|_| invalid("invalid Bitbucket comments response".to_owned()))?;
            let (verdict, following) = bitbucket_comments_page_verdict(
                &page,
                &path,
                pr.number().get(),
                head,
                reviewers,
                commit_comment,
            )
            .map_err(invalid)?;
            if verdict == ReviewVerdict::Published {
                return Ok(true);
            }
            let Some(next_path) = following else {
                break;
            };
            if page_index == 19 {
                return Err(invalid(
                    "Bitbucket verdict lookup exceeded the page limit".to_owned(),
                ));
            }
            next = next_path;
        }
    }
    Ok(false)
}

fn commit_hash_matches(full: &CommitSha, reported: &str) -> bool {
    CommitSha::parse(reported).map_or_else(
        |_| CommitSha::is_abbreviated(reported) && full.as_str().starts_with(reported),
        |parsed| &parsed == full,
    )
}

fn parse_bitbucket_merged_pr(
    repository: &RepositoryId,
    row: &serde_json::Value,
) -> Option<CleanupMergedPullRequest> {
    let text = |pointer| row.pointer(pointer).and_then(serde_json::Value::as_str);
    let same_repository =
        |pointer| text(pointer).is_some_and(|name| name.eq_ignore_ascii_case(repository.as_str()));
    let number = PullRequestNumber::new(row.get("id")?.as_u64()?).ok()?;
    if text("/state") != Some("MERGED")
        || !same_repository("/source/repository/full_name")
        || !same_repository("/destination/repository/full_name")
    {
        return None;
    }
    let destination_branch = text("/destination/branch/name")?.trim();
    if destination_branch.is_empty() {
        return None;
    }
    let merge_commit = text("/merge_commit/hash")?;
    if !CommitSha::is_abbreviated(merge_commit) && CommitSha::parse(merge_commit).is_err() {
        return None;
    }
    let source_head_hash = text("/source/commit/hash")
        .filter(|hash| CommitSha::is_abbreviated(hash) || CommitSha::parse(*hash).is_ok())
        .map(str::to_owned);
    Some(CleanupMergedPullRequest {
        key: PullRequestKey::new(Forge::Bitbucket, repository.clone(), number),
        destination_branch: destination_branch.to_owned(),
        source_head_hash,
        merge_commit: merge_commit.to_owned(),
    })
}
