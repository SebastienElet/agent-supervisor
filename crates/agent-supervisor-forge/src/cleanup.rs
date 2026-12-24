use std::{process::Command, time::Duration};

use agent_supervisor_domain::{CommitSha, PullRequestNumber, RepositoryId};
use agent_supervisor_process::command::{RunnerError, execute_command};
use serde::Deserialize;

use crate::Result;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPullRequest {
    pub state: String,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub head_ref_oid: CommitSha,
    pub is_cross_repository: bool,
    pub merge_commit: Option<MergeCommit>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPullRequestSummary {
    pub number: PullRequestNumber,
    #[serde(flatten)]
    pub pull_request: CleanupPullRequest,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MergeCommit {
    pub oid: CommitSha,
}

pub trait CleanupForgePort {
    /// # Errors
    /// Returns a machine-readable reason if pull request lookup fails or returns malformed data.
    fn view_pull_request(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<CleanupPullRequest>;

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
    fn view_pull_request(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<CleanupPullRequest> {
        let number = number.to_string();
        let stdout = self.run_gh(&[
            "pr",
            "view",
            &number,
            "--repo",
            repository.as_str(),
            "--json",
            "state,baseRefName,headRefName,headRefOid,isCrossRepository,mergeCommit",
        ])?;
        serde_json::from_str(&stdout).map_err(|_| "invalid_pull_request".to_owned())
    }

    fn list_pull_requests_for_branch(
        &self,
        repository: &RepositoryId,
        branch: &str,
    ) -> Result<Vec<CleanupPullRequestSummary>> {
        if branch.is_empty() || branch.starts_with('-') {
            return Err("invalid_branch".to_owned());
        }
        let stdout = self.run_gh(&[
            "pr",
            "list",
            "--repo",
            repository.as_str(),
            "--state",
            "all",
            "--head",
            branch,
            "--json",
            "number,state,baseRefName,headRefName,headRefOid,isCrossRepository,mergeCommit",
        ])?;
        serde_json::from_str(&stdout).map_err(|_| "invalid_pull_request".to_owned())
    }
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
        let merge = "b".repeat(40);
        let raw = format!(
            r#"[{{"number":223,"state":"MERGED","baseRefName":"main","headRefName":"issue-221-workflow","headRefOid":"{sha}","isCrossRepository":false,"mergeCommit":{{"oid":"{merge}"}}}}]"#
        );
        let parsed: Vec<CleanupPullRequestSummary> =
            serde_json::from_str(&raw).map_err(|err| err.to_string())?;
        assert_eq!(parsed.len(), 1);
        let first = parsed.first().ok_or_else(|| "missing summary".to_owned())?;
        assert_eq!(first.number.get(), 223);
        assert_eq!(first.pull_request.state, "MERGED");
        assert_eq!(first.pull_request.head_ref_name, "issue-221-workflow");
        assert_eq!(first.pull_request.head_ref_oid.as_str(), sha);
        assert_eq!(
            first
                .pull_request
                .merge_commit
                .as_ref()
                .map(|commit| commit.oid.as_str()),
            Some(merge.as_str())
        );
        Ok(())
    }
}
