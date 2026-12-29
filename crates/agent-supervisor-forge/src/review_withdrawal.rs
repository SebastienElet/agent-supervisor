use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::Value;

use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithdrawReviewOutcome {
    Withdrawn,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GithubReviewer {
    pub aliases: Vec<String>,
    pub login: Option<String>,
    pub database_id: Option<String>,
}

pub(crate) const GITHUB_REVIEW_REQUESTS_SELECTION: &str = "reviewRequests(first:100) { pageInfo { hasNextPage } nodes { requestedReviewer { __typename ... on User { login databaseId } ... on Team { slug } ... on Bot { login } ... on Mannequin { login } } } }";

pub(crate) fn parse_github_review_requests(connection: &Value) -> Result<Vec<GithubReviewer>> {
    if connection
        .pointer("/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err("Incomplete review requests".into());
    }
    let nodes = connection
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or("Missing review requests")?;
    let mut reviewers = Vec::with_capacity(nodes.len());
    for node in nodes {
        let reviewer = node
            .get("requestedReviewer")
            .filter(|value| !value.is_null())
            .ok_or("Incomplete review requests")?;
        let typename = reviewer.get("__typename").and_then(Value::as_str);
        match typename {
            Some("User") | None => {
                let login = reviewer
                    .get("login")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_owned);
                let database_id = reviewer
                    .get("databaseId")
                    .and_then(Value::as_u64)
                    .map(|id| id.to_string());
                if login.is_none() && database_id.is_none() {
                    return Err("Incomplete review requests".into());
                }
                let mut aliases = Vec::new();
                if let Some(ref value) = login {
                    aliases.push(value.clone());
                }
                if let Some(ref id) = database_id {
                    aliases.push(id.clone());
                }
                reviewers.push(GithubReviewer {
                    aliases,
                    login,
                    database_id,
                });
            }
            Some("Team") => {
                let slug = reviewer
                    .get("slug")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("unknown");
                reviewers.push(GithubReviewer {
                    aliases: vec![format!("team:{slug}")],
                    login: None,
                    database_id: None,
                });
            }
            Some(kind @ ("Bot" | "Mannequin")) => {
                let name = reviewer
                    .get("login")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("unknown");
                let prefix = kind.to_ascii_lowercase();
                reviewers.push(GithubReviewer {
                    aliases: vec![format!("{prefix}:{name}")],
                    login: None,
                    database_id: None,
                });
            }
            Some(other) => {
                reviewers.push(GithubReviewer {
                    aliases: vec![format!("reviewer:{other}")],
                    login: None,
                    database_id: None,
                });
            }
        }
    }
    Ok(reviewers)
}

pub(crate) fn withdraw_github_review_request(
    commands: &dyn JsonCommandRunner,
    repository: &str,
    number: u64,
    reviewer_login: &str,
) -> Result<WithdrawReviewOutcome> {
    let login = reviewer_login.trim();
    if login.is_empty()
        || login != reviewer_login
        || login
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("Invalid GitHub reviewer login for withdrawal".into());
    }
    let result = commands.run(
        "gh",
        &[
            "api".into(),
            "--hostname".into(),
            "github.com".into(),
            format!("repos/{repository}/pulls/{number}/requested_reviewers"),
            "--method".into(),
            "DELETE".into(),
            "-f".into(),
            format!("reviewers[]={login}"),
        ],
    )?;
    if let Some(remaining) = result.get("requested_reviewers").and_then(Value::as_array)
        && remaining.iter().any(|entry| {
            entry
                .get("login")
                .and_then(Value::as_str)
                .is_some_and(|other| other.eq_ignore_ascii_case(login))
        })
    {
        return Err("GitHub did not confirm reviewer withdrawal".into());
    }
    Ok(WithdrawReviewOutcome::Withdrawn)
}
