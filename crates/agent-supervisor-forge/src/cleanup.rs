use std::{process::Command, time::Duration};

use agent_supervisor_domain::{ActorId, CommitSha, ExternalId, PullRequestNumber, RepositoryId};
use agent_supervisor_process::command::execute_command;
use serde::Deserialize;

use crate::Result;

#[derive(Debug, Clone, Deserialize)]
pub struct CleanupMergeCommit {
    pub oid: CommitSha,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPullRequest {
    pub state: String,
    pub is_draft: bool,
    pub author: CleanupAuthor,
    pub head_ref_name: String,
    pub head_ref_oid: CommitSha,
    pub is_cross_repository: bool,
    #[serde(default)]
    pub base_ref_name: Option<String>,
    #[serde(default)]
    pub merge_commit: Option<CleanupMergeCommit>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPullRequestSummary {
    pub number: PullRequestNumber,
    #[serde(flatten)]
    pub pull_request: CleanupPullRequest,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CleanupAuthor {
    pub login: ActorId,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupIssue {
    pub id: ExternalId,
    pub number: PullRequestNumber,
    pub state: String,
    pub state_reason: String,
    pub author: CleanupAuthor,
    pub assignees: Vec<CleanupAuthor>,
    pub labels: Vec<CleanupLabel>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CleanupLabel {
    pub name: String,
}

pub trait CleanupForgePort {
    /// # Errors
    /// Returns a machine-readable reason if the authenticated GitHub actor is unavailable.
    fn authenticated_actor(&self) -> Result<ActorId>;

    /// # Errors
    /// Returns a machine-readable reason if the authenticated GitHub actor ID is unavailable.
    fn authenticated_actor_id(&self) -> Result<Option<ActorId>> {
        Ok(None)
    }

    /// # Errors
    /// Returns a machine-readable reason if issue lookup fails or returns malformed data.
    fn view_issue(
        &self,
        repository: &RepositoryId,
        number: PullRequestNumber,
    ) -> Result<CleanupIssue>;

    /// # Errors
    /// Returns a machine-readable reason if listing pull requests for `branch` fails or returns
    /// malformed data.
    fn list_pull_requests_for_branch(
        &self,
        repository: &RepositoryId,
        branch: &str,
    ) -> Result<Vec<CleanupPullRequestSummary>>;

    /// # Errors
    /// Returns a machine-readable reason if review verdict lookup fails or returns malformed data.
    fn review_verdict_published(
        &self,
        _repository: &RepositoryId,
        _number: PullRequestNumber,
        _head: &CommitSha,
        _reviewers: &[&str],
    ) -> Result<bool> {
        Ok(false)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GithubCleanupAdapter {
    pub timeout: Duration,
}

impl GithubCleanupAdapter {
    fn run_gh(&self, args: &[&str]) -> Result<String> {
        let output = execute_command(Command::new("gh").args(args), self.timeout)
            .map_err(|error| error.as_code().to_owned())?;
        if output.exit_code != Some(0) || !output.stderr.is_empty() {
            return Err("command_failed".to_owned());
        }
        Ok(output.stdout)
    }
}

impl CleanupForgePort for GithubCleanupAdapter {
    fn authenticated_actor(&self) -> Result<ActorId> {
        let login = self.run_gh(&["api", "--hostname", "github.com", "user", "--jq", ".login"])?;
        ActorId::parse(login.trim()).map_err(|_| "invalid_forge_actor".to_owned())
    }

    fn authenticated_actor_id(&self) -> Result<Option<ActorId>> {
        let id = self.run_gh(&["api", "--hostname", "github.com", "user", "--jq", ".id"])?;
        ActorId::parse(id.trim())
            .map(Some)
            .map_err(|_| "invalid_forge_actor".to_owned())
    }

    fn view_issue(
        &self,
        repository: &RepositoryId,
        number: PullRequestNumber,
    ) -> Result<CleanupIssue> {
        let stdout = self.run_gh(&[
            "issue",
            "view",
            &number.to_string(),
            "--repo",
            repository.as_str(),
            "--json",
            "id,number,state,stateReason,author,assignees,labels",
        ])?;
        let issue: CleanupIssue = serde_json::from_str(&stdout).map_err(|_| "invalid_issue")?;
        if issue.number != number || issue.assignees.len() >= 100 || issue.labels.len() >= 100 {
            return Err("invalid_issue".to_owned());
        }
        Ok(issue)
    }

    fn list_pull_requests_for_branch(
        &self,
        repository: &RepositoryId,
        branch: &str,
    ) -> Result<Vec<CleanupPullRequestSummary>> {
        let stdout = self.run_gh(&branch_pull_request_args(repository, branch)?)?;
        serde_json::from_str(&stdout).map_err(|_| "invalid_pull_request".to_owned())
    }

    fn review_verdict_published(
        &self,
        repository: &RepositoryId,
        number: PullRequestNumber,
        head: &CommitSha,
        reviewers: &[&str],
    ) -> Result<bool> {
        let marker = crate::dispatch::review_verdict::verdict_marker(number.get(), head);
        let reviews_endpoint = format!("repos/{repository}/pulls/{number}/reviews?per_page=100");
        let reviews_stdout = self.run_gh(&[
            "api",
            "--hostname",
            "github.com",
            &reviews_endpoint,
            "--paginate",
            "--slurp",
        ])?;
        let reviews_pages: serde_json::Value =
            serde_json::from_str(&reviews_stdout).map_err(|_| "invalid_review_verdict")?;
        if crate::dispatch::review_verdict::github_reviews_have_verdict(
            &reviews_pages,
            head,
            reviewers,
            &marker,
        )
        .map_err(|_| "invalid_review_verdict".to_owned())?
        {
            return Ok(true);
        }
        let comments_endpoint = format!("repos/{repository}/issues/{number}/comments?per_page=100");
        let comments_stdout = self.run_gh(&[
            "api",
            "--hostname",
            "github.com",
            &comments_endpoint,
            "--paginate",
            "--slurp",
        ])?;
        let comments_pages: serde_json::Value =
            serde_json::from_str(&comments_stdout).map_err(|_| "invalid_review_verdict")?;
        crate::dispatch::review_verdict::github_comments_have_verdict(
            &comments_pages,
            reviewers,
            &marker,
        )
        .map_err(|_| "invalid_review_verdict".to_owned())
    }
}

pub(crate) fn branch_pull_request_args<'a>(
    repository: &'a RepositoryId,
    branch: &'a str,
) -> Result<[&'a str; 10]> {
    if branch.is_empty() || branch.starts_with('-') {
        return Err("invalid_branch".to_owned());
    }
    Ok([
        "pr",
        "list",
        "--repo",
        repository.as_str(),
        "--state",
        "all",
        "--head",
        branch,
        "--json",
        "number,state,isDraft,author,headRefName,headRefOid,baseRefName,mergeCommit,isCrossRepository",
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_pull_requests_rejects_empty_and_option_like_branch_names() -> Result<()> {
        let adapter = GithubCleanupAdapter {
            timeout: Duration::from_secs(1),
        };
        let repo = RepositoryId::parse("acme-corp/service").map_err(|err| err.to_string())?;
        for invalid in ["", "-", "--state"] {
            assert_eq!(
                adapter
                    .list_pull_requests_for_branch(&repo, invalid)
                    .err()
                    .as_deref(),
                Some("invalid_branch")
            );
        }
        Ok(())
    }

    #[test]
    fn cleanup_pull_request_summary_deserializes_gh_pr_list_shape() -> Result<()> {
        let sha = "a".repeat(40);
        let merge_sha = "b".repeat(40);
        let raw = format!(
            r#"[{{"number":223,"state":"MERGED","headRefName":"issue-221-workflow","headRefOid":"{sha}","baseRefName":"main","mergeCommit":{{"oid":"{merge_sha}"}},"isCrossRepository":false,"isDraft":false,"author":{{"login":"work-bot"}}}}]"#
        );
        let parsed: Vec<CleanupPullRequestSummary> =
            serde_json::from_str(&raw).map_err(|err| err.to_string())?;
        assert_eq!(parsed.len(), 1);
        let first = parsed.first().ok_or_else(|| "missing summary".to_owned())?;
        assert_eq!(first.number.get(), 223);
        assert_eq!(first.pull_request.state, "MERGED");
        assert_eq!(first.pull_request.head_ref_name, "issue-221-workflow");
        assert_eq!(first.pull_request.head_ref_oid.as_str(), sha);
        assert_eq!(first.pull_request.base_ref_name.as_deref(), Some("main"));
        assert_eq!(
            first
                .pull_request
                .merge_commit
                .as_ref()
                .map(|commit| commit.oid.as_str()),
            Some(merge_sha.as_str())
        );
        assert_eq!(first.pull_request.author.login.as_str(), "work-bot");
        Ok(())
    }

    #[test]
    fn github_review_verdict_matches_changes_requested_only_for_reviewed_head_and_reviewer()
    -> Result<()> {
        let head = CommitSha::parse("a".repeat(40)).map_err(|err| err.to_string())?;
        let other = CommitSha::parse("b".repeat(40)).map_err(|err| err.to_string())?;
        let marker = crate::dispatch::review_verdict::verdict_marker(7, &head);
        let matching = serde_json::json!([[{
            "state": "CHANGES_REQUESTED",
            "commit_id": head.as_str(),
            "submitted_at": "2026-12-30T10:00:00Z",
            "body": "Please fix edge case",
            "user": {"login": "work-bot", "id": 1001}
        }]]);
        assert!(
            crate::dispatch::review_verdict::github_reviews_have_verdict(
                &matching,
                &head,
                &["work-bot"],
                &marker,
            )?
        );
        assert!(
            crate::dispatch::review_verdict::github_reviews_have_verdict(
                &matching,
                &head,
                &["1001"],
                &marker,
            )?
        );
        assert!(
            !crate::dispatch::review_verdict::github_reviews_have_verdict(
                &matching,
                &other,
                &["work-bot"],
                &marker,
            )?
        );
        assert!(
            !crate::dispatch::review_verdict::github_reviews_have_verdict(
                &matching,
                &head,
                &["other-reviewer"],
                &marker,
            )?
        );
        assert!(
            !crate::dispatch::review_verdict::github_reviews_have_verdict(
                &serde_json::json!([[]]),
                &head,
                &["work-bot"],
                &marker,
            )?
        );
        Ok(())
    }
}
