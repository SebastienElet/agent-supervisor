mod bitbucket;

use agent_supervisor_domain::{CommitSha, Forge, PullRequestKey, PullRequestState};
use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::Value;

use crate::Result;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MergeQueueStatus {
    NotConfigured,
    Queued,
    OutsideQueue,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ApprovedMergeQueueState {
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_matches: bool,
    pub approved_by_reviewer: bool,
    pub base_ref_name: Option<String>,
    pub author: Option<String>,
    pub queue: MergeQueueStatus,
}

impl ApprovedMergeQueueState {
    #[must_use]
    pub const fn is_open_ready(&self) -> bool {
        matches!(self.state, PullRequestState::Open) && !self.is_draft
    }
}

/// Inspects live pull request approval by `reviewer` and merge queue membership.
///
/// # Errors
/// Returns an error when the forge response is missing, malformed, truncated, or unreadable.
pub fn approved_merge_queue_state(
    commands: &dyn JsonCommandRunner,
    bitbucket_context: Option<&str>,
    pr: &PullRequestKey,
    head: &CommitSha,
    destination_branch: Option<&str>,
    reviewer: &str,
) -> Result<ApprovedMergeQueueState> {
    match pr.forge() {
        Forge::Github => github(commands, pr, head, reviewer),
        Forge::Bitbucket => bitbucket::inspect(
            commands,
            bitbucket_context,
            pr,
            head,
            destination_branch,
            reviewer,
        ),
        Forge::Gitlab => Err("Unsupported merge queue forge".to_owned()),
    }
}

fn github(
    commands: &dyn JsonCommandRunner,
    pr: &PullRequestKey,
    head: &CommitSha,
    reviewer: &str,
) -> Result<ApprovedMergeQueueState> {
    let (owner, name) = pr
        .repository()
        .as_str()
        .split_once('/')
        .ok_or("Invalid GitHub repository")?;
    let query = "query($owner:String!,$name:String!,$number:Int!) { repository(owner:$owner,name:$name) { nameWithOwner pullRequest(number:$number) { state isDraft headRefOid baseRefName author { login } isMergeQueueEnabled isInMergeQueue latestOpinionatedReviews(first: 100) { pageInfo { hasNextPage } nodes { state author { login ... on User { databaseId } } } } } } }";
    let result = commands.run(
        "gh",
        &[
            "api".into(),
            "--hostname".into(),
            "github.com".into(),
            "graphql".into(),
            "-f".into(),
            format!("query={query}"),
            "-f".into(),
            format!("owner={owner}"),
            "-f".into(),
            format!("name={name}"),
            "-F".into(),
            format!("number={}", pr.number()),
        ],
    )?;
    if result.get("errors").is_some_and(|errors| {
        !errors.is_null() && errors.as_array().is_none_or(|list| !list.is_empty())
    }) {
        return Err("Incomplete GitHub merge queue evidence".to_owned());
    }
    let repo_obj = result
        .pointer("/data/repository")
        .ok_or("Missing GitHub repository in merge queue check")?;
    if repo_obj
        .get("nameWithOwner")
        .and_then(Value::as_str)
        .is_none_or(|actual| !actual.eq_ignore_ascii_case(pr.repository().as_str()))
    {
        return Err("GitHub repository identity mismatch during merge queue check".to_owned());
    }
    let pr_obj = repo_obj
        .get("pullRequest")
        .filter(|value| !value.is_null())
        .ok_or("Missing GitHub pull request in merge queue check")?;
    parse_github_pull_request(pr_obj, head, reviewer)
}

fn parse_github_pull_request(
    pr_obj: &Value,
    head: &CommitSha,
    reviewer: &str,
) -> Result<ApprovedMergeQueueState> {
    let state = match pr_obj
        .get("state")
        .and_then(Value::as_str)
        .ok_or("Missing GitHub pull request state")?
    {
        "OPEN" => PullRequestState::Open,
        "MERGED" => PullRequestState::Merged,
        "CLOSED" => PullRequestState::Closed,
        other => return Err(format!("Unknown GitHub pull request state `{other}`")),
    };
    let is_draft = pr_obj
        .get("isDraft")
        .and_then(Value::as_bool)
        .ok_or("Missing GitHub pull request draft flag")?;
    let head_matches = pr_obj
        .get("headRefOid")
        .and_then(Value::as_str)
        .ok_or("Missing GitHub pull request headRefOid")?
        == head.as_str();
    let is_merge_queue_enabled = pr_obj
        .get("isMergeQueueEnabled")
        .and_then(Value::as_bool)
        .ok_or("Missing GitHub isMergeQueueEnabled field")?;
    let is_in_merge_queue = pr_obj
        .get("isInMergeQueue")
        .and_then(Value::as_bool)
        .ok_or("Missing GitHub isInMergeQueue field")?;
    let approved_by_reviewer = github_approved_by_reviewer(pr_obj, reviewer)?;
    let queue = if is_in_merge_queue {
        MergeQueueStatus::Queued
    } else if is_merge_queue_enabled {
        MergeQueueStatus::OutsideQueue
    } else {
        MergeQueueStatus::NotConfigured
    };
    Ok(ApprovedMergeQueueState {
        state,
        is_draft,
        head_matches,
        approved_by_reviewer,
        base_ref_name: pr_obj
            .get("baseRefName")
            .and_then(Value::as_str)
            .map(str::to_owned),
        author: pr_obj
            .pointer("/author/login")
            .and_then(Value::as_str)
            .map(str::to_owned),
        queue,
    })
}

fn github_approved_by_reviewer(pr_obj: &Value, reviewer: &str) -> Result<bool> {
    let reviews = pr_obj
        .get("latestOpinionatedReviews")
        .ok_or("Missing GitHub latestOpinionatedReviews")?;
    if reviews
        .pointer("/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err("Truncated GitHub latestOpinionatedReviews".to_owned());
    }
    let nodes = reviews
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or("Missing GitHub latestOpinionatedReviews nodes")?;
    for node in nodes {
        let Some(review_state) = node.get("state").and_then(Value::as_str) else {
            return Err("Missing GitHub review state".to_owned());
        };
        if review_state == "APPROVED" && github_review_matches_reviewer(node, reviewer)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn github_review_matches_reviewer(node: &Value, reviewer: &str) -> Result<bool> {
    let Some(author) = node.get("author").filter(|author| !author.is_null()) else {
        return Ok(false);
    };
    if let Ok(expected_id) = reviewer.parse::<u64>() {
        return Ok(author.get("databaseId").and_then(Value::as_u64) == Some(expected_id));
    }
    let login = author
        .get("login")
        .and_then(Value::as_str)
        .ok_or("Missing GitHub review author login")?;
    Ok(login.eq_ignore_ascii_case(reviewer))
}
