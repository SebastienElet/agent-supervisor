use std::{process::Command, time::Duration};

use agent_supervisor_domain::{ActorId, CommitSha, ExternalId, PullRequestNumber, RepositoryId};
use agent_supervisor_process::command::{RunnerError, execute_command};
use serde::Deserialize;

use crate::Result;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPullRequest {
    pub state: String,
    pub is_draft: bool,
    pub author: CleanupAuthor,
    pub head_ref_name: String,
    pub head_ref_oid: CommitSha,
    pub is_cross_repository: bool,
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
}

#[derive(Debug, Clone, Copy)]
pub struct GithubCleanupAdapter {
    pub timeout: Duration,
}

impl GithubCleanupAdapter {
    fn run_gh(&self, args: &[&str]) -> Result<String> {
        let output =
            execute_command(Command::new("gh").args(args), self.timeout).map_err(|error| {
                match error {
                    RunnerError::TimedOut { .. } => "command_timeout",
                    RunnerError::OutputTooLarge { .. } => "command_output_too_large",
                    RunnerError::InvalidUtf8 => "command_invalid_utf8",
                    RunnerError::SpawnFailed(_) | RunnerError::Io(_) => "command_unavailable",
                }
                .to_owned()
            })?;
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
        "number,state,isDraft,author,headRefName,headRefOid,isCrossRepository",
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
        let raw = format!(
            r#"[{{"number":223,"state":"MERGED","headRefName":"issue-221-workflow","headRefOid":"{sha}","isCrossRepository":false,"isDraft":false,"author":{{"login":"work-bot"}}}}]"#
        );
        let parsed: Vec<CleanupPullRequestSummary> =
            serde_json::from_str(&raw).map_err(|err| err.to_string())?;
        assert_eq!(parsed.len(), 1);
        let first = parsed.first().ok_or_else(|| "missing summary".to_owned())?;
        assert_eq!(first.number.get(), 223);
        assert_eq!(first.pull_request.state, "MERGED");
        assert_eq!(first.pull_request.head_ref_name, "issue-221-workflow");
        assert_eq!(first.pull_request.head_ref_oid.as_str(), sha);
        assert_eq!(first.pull_request.author.login.as_str(), "work-bot");
        Ok(())
    }
}
