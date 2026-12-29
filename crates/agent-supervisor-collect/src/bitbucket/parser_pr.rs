use std::collections::BTreeSet;

use serde_json::Value;

use agent_supervisor_domain::{
    ActorId, CommitSha, Forge, NonEmptyText, PullRequestInput, PullRequestNumber, PullRequestState,
    RepositoryId, ReviewerAssignment, Timestamp,
};

use super::{
    BitbucketEdition, BitbucketError,
    parser::{actor, edition_fields, integer, invalid, nested, nested_path, string, timestamp},
};

pub(super) fn pull_request(
    repository: &RepositoryId,
    value: &Value,
    edition: BitbucketEdition,
    mut resolve_cloud_sha: impl FnMut(&str) -> Result<CommitSha, BitbucketError>,
) -> Result<PullRequestInput, BitbucketError> {
    let fields = edition_fields(edition);
    if edition == BitbucketEdition::Cloud
        && let Some(dest_repo) = value
            .pointer("/destination/repository/full_name")
            .and_then(Value::as_str)
        && !dest_repo.eq_ignore_ascii_case(repository.as_str())
    {
        return Err(invalid("destination repository"));
    }
    let raw_head_sha = string(
        nested_path(value, fields.head_sha_path)?,
        fields.head_sha_field,
    )?;
    let author = actor(nested_path(value, fields.author_path)?, edition)?;
    let updated_at = timestamp(value, fields.updated_at, edition)?;
    let state = match string(value, "state")? {
        "OPEN" => PullRequestState::Open,
        "MERGED" => PullRequestState::Merged,
        "DECLINED" | "SUPERSEDED" => PullRequestState::Closed,
        _ => return Err(invalid("pull request state")),
    };
    let is_draft = value
        .get("draft")
        .map(|entry| entry.as_bool().ok_or_else(|| invalid("draft")))
        .transpose()?
        .unwrap_or(false);
    let number = PullRequestNumber::new(integer(value, "id")?)?;
    let title = NonEmptyText::parse(string(value, "title")?)?;
    let head_sha = parse_commit_sha(raw_head_sha, edition, &mut resolve_cloud_sha)?;
    let merge_commit_sha = if state == PullRequestState::Merged {
        value
            .pointer(fields.merge_commit_ptr)
            .and_then(Value::as_str)
            .filter(|hash| !hash.is_empty())
            .map(|raw_merge_sha| parse_commit_sha(raw_merge_sha, edition, &mut resolve_cloud_sha))
            .transpose()?
    } else {
        None
    };
    Ok(PullRequestInput {
        forge: Forge::Bitbucket,
        repository: repository.clone(),
        number,
        title,
        source_branch: pull_request_branch(value, edition),
        destination_branch: value
            .pointer(fields.destination_branch_ptr)
            .and_then(Value::as_str)
            .and_then(|name| NonEmptyText::parse(name).ok()),
        state,
        is_draft,
        head_sha,
        merge_commit_sha,
        author,
        updated_at,
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })
}

fn parse_commit_sha(
    raw: &str,
    edition: BitbucketEdition,
    resolve_cloud_sha: &mut impl FnMut(&str) -> Result<CommitSha, BitbucketError>,
) -> Result<CommitSha, BitbucketError> {
    match CommitSha::parse(raw) {
        Ok(sha) => Ok(sha),
        Err(_) if edition == BitbucketEdition::Cloud && CommitSha::is_abbreviated(raw) => {
            resolve_cloud_sha(raw)
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn pull_request_branch(
    value: &Value,
    edition: BitbucketEdition,
) -> Option<NonEmptyText> {
    value
        .pointer(edition_fields(edition).source_branch_ptr)
        .and_then(Value::as_str)
        .and_then(|name| NonEmptyText::parse(name).ok())
}

pub(super) fn requested_reviewers(pr: &Value) -> Result<Option<Vec<ActorId>>, BitbucketError> {
    let Some(reviewers) = pr.get("reviewers").and_then(Value::as_array) else {
        return Ok(None);
    };
    let Some(participants) = pr.get("participants").and_then(Value::as_array) else {
        return Ok(None);
    };
    let completed = participants
        .iter()
        .filter(|participant| {
            participant.get("approved").and_then(Value::as_bool) == Some(true)
                || matches!(
                    participant.get("state").and_then(Value::as_str),
                    Some("approved" | "changes_requested")
                )
        })
        .map(|participant| actor(nested(participant, "user")?, BitbucketEdition::Cloud))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let pending = reviewers
        .iter()
        .map(|reviewer| actor(reviewer, BitbucketEdition::Cloud))
        .filter(|reviewer| {
            reviewer
                .as_ref()
                .map_or(true, |user| !completed.contains(user))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(pending))
}

pub(super) fn reviewer_assignments(
    pr: &Value,
) -> Result<Option<Vec<ReviewerAssignment>>, BitbucketError> {
    let Some(reviewers) = pr.get("reviewers").and_then(Value::as_array) else {
        return Ok(None);
    };
    let assignments = reviewers
        .iter()
        .map(|reviewer| {
            let uuid = actor(reviewer, BitbucketEdition::Cloud)?;
            Ok(ReviewerAssignment {
                aliases: vec![uuid],
                login: None,
            })
        })
        .collect::<Result<Vec<_>, BitbucketError>>()?;
    Ok(Some(assignments))
}

pub(super) fn pull_request_updated_at(
    value: &Value,
    edition: BitbucketEdition,
) -> Option<Timestamp> {
    timestamp(value, edition_fields(edition).updated_at, edition).ok()
}

pub(super) fn cloud_count_is_zero(value: &Value, field: &str) -> bool {
    value.get(field).and_then(Value::as_u64) == Some(0)
}
