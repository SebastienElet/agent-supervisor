use agent_supervisor_domain::{CommitSha, Forge, PullRequestKey};
use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::Value;

use crate::Result;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReviewVerdict {
    Published,
    Missing,
    UnscopedCommitComment,
}

pub fn verdict_marker(number: u64, head: &CommitSha) -> String {
    format!("<!-- pr-verdict:{number}:{} -->", &head.as_str()[..12])
}

/// # Errors
/// Returns an error when the forge cannot provide a complete verdict lookup.
pub fn review_verdict(
    commands: &dyn JsonCommandRunner,
    bitbucket_context: Option<&str>,
    pr: &PullRequestKey,
    head: &CommitSha,
    reviewer: &str,
) -> Result<ReviewVerdict> {
    let marker = verdict_marker(pr.number().get(), head);
    match pr.forge() {
        Forge::Github => github(commands, pr, head, reviewer, &marker),
        Forge::Bitbucket => bitbucket(commands, bitbucket_context, pr, head, reviewer, &marker),
        Forge::Gitlab => Err("Unsupported review verdict forge".to_owned()),
    }
}

fn github(
    commands: &dyn JsonCommandRunner,
    pr: &PullRequestKey,
    head: &CommitSha,
    reviewer: &str,
    marker: &str,
) -> Result<ReviewVerdict> {
    let read = |endpoint: String| {
        let pages = commands.run(
            "gh",
            &[
                "api".into(),
                "--hostname".into(),
                "github.com".into(),
                endpoint,
                "--paginate".into(),
                "--slurp".into(),
            ],
        )?;
        let pages = pages
            .as_array()
            .filter(|pages| !pages.is_empty())
            .ok_or("Missing GitHub pages")?;
        pages.iter().try_fold(Vec::new(), |mut rows, page| {
            rows.extend(
                page.as_array()
                    .ok_or("Invalid GitHub page")?
                    .iter()
                    .cloned(),
            );
            Ok::<_, String>(rows)
        })
    };
    let repo = pr.repository();
    let number = pr.number();
    for row in read(format!("repos/{repo}/pulls/{number}/reviews?per_page=100"))? {
        let body = row.get("body").and_then(Value::as_str).unwrap_or_default();
        let status = crate::github::text(&row, "/state")?;
        let is_verdict = ["APPROVED", "CHANGES_REQUESTED"].contains(&status)
            || status == "COMMENTED" && (marked(body, marker) || engine_verdict(body, head));
        if is_verdict
            && github_author(&row, reviewer)?
            && crate::github::text(&row, "/commit_id")? == head.as_str()
        {
            if crate::github::text(&row, "/submitted_at")?.is_empty() {
                return Err("Missing GitHub review submission timestamp".to_owned());
            }
            return Ok(ReviewVerdict::Published);
        }
    }
    for row in read(format!(
        "repos/{repo}/issues/{number}/comments?per_page=100"
    ))? {
        let body = row
            .get("body")
            .and_then(Value::as_str)
            .ok_or("Missing GitHub comment body")?;
        if marked(body, marker) && github_author(&row, reviewer)? {
            return Ok(ReviewVerdict::Published);
        }
    }
    Ok(ReviewVerdict::Missing)
}

fn github_author(row: &Value, reviewer: &str) -> Result<bool> {
    let Some(user) = row.get("user").filter(|user| !user.is_null()) else {
        return Ok(false);
    };
    if let Ok(id) = reviewer.parse::<u64>() {
        return user
            .get("id")
            .and_then(Value::as_u64)
            .map(|author| author == id)
            .ok_or("Missing GitHub reviewer ID")
            .map_err(str::to_owned);
    }
    Ok(crate::github::text(row, "/user/login")?.eq_ignore_ascii_case(reviewer))
}

fn bitbucket(
    commands: &dyn JsonCommandRunner,
    context: Option<&str>,
    pr: &PullRequestKey,
    head: &CommitSha,
    reviewer: &str,
    marker: &str,
) -> Result<ReviewVerdict> {
    let root = format!("/repositories/{}", pr.repository());
    let mut unscoped = false;
    for (path, commit_comment) in [
        (
            format!("{root}/pullrequests/{}/comments", pr.number()),
            false,
        ),
        (format!("{root}/commit/{head}/comments"), true),
    ] {
        let mut next = format!("{path}?pagelen=100");
        for page_index in 0..20 {
            let mut args = vec!["api".into(), next, "--method".into(), "GET".into()];
            args.extend(
                context
                    .into_iter()
                    .flat_map(|value| ["--context".into(), value.into()]),
            );
            let page = commands.run("bkt", &args)?;
            for row in page
                .get("values")
                .and_then(Value::as_array)
                .ok_or("Missing Bitbucket comments")?
            {
                let ignored = [
                    row.get("deleted").and_then(Value::as_bool) == Some(true),
                    row.get("parent").is_some_and(|v| !v.is_null()),
                    row.get("inline").is_some_and(|v| !v.is_null()),
                ]
                .into_iter()
                .any(std::convert::identity);
                if ignored {
                    continue;
                }
                let body = crate::github::text(row, "/content/raw")?;
                let is_marked = marked(body, marker);
                let is_unscoped = commit_comment && engine_verdict(body, head);
                let author_matches = (is_marked || is_unscoped)
                    && crate::github::text(row, "/user/uuid")?
                        .trim_matches(['{', '}'])
                        .eq_ignore_ascii_case(reviewer.trim_matches(['{', '}']));
                if author_matches && is_marked {
                    return Ok(ReviewVerdict::Published);
                }
                unscoped |= author_matches;
            }
            let Some(link) = page.get("next").filter(|link| !link.is_null()) else {
                break;
            };
            let query = link
                .as_str()
                .and_then(|link| link.strip_prefix("https://api.bitbucket.org/2.0"))
                .and_then(|link| link.strip_prefix(&path))
                .filter(|query| query.starts_with('?') && !query.chars().any(char::is_control))
                .ok_or("Invalid Bitbucket comment pagination")?;
            if page_index == 19 {
                return Err("Bitbucket verdict lookup exceeded the page limit".to_owned());
            }
            next = format!("{path}{query}");
        }
    }
    Ok(if unscoped {
        ReviewVerdict::UnscopedCommitComment
    } else {
        ReviewVerdict::Missing
    })
}

fn marked(body: &str, marker: &str) -> bool {
    body.lines().next() == Some(marker)
}

fn engine_verdict(body: &str, head: &CommitSha) -> bool {
    body.lines()
        .next()
        .and_then(|line| line.strip_prefix("Evaluated commit: "))
        == Some(head.as_str())
        && ["## Changes", "## Tests", "## Caveats"]
            .iter()
            .all(|section| body.lines().any(|line| &line == section))
}
