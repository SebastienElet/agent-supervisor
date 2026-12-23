use std::{process::Command, time::Duration};

use agent_supervisor_domain::{CommitSha, RepositoryId};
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
}

#[derive(Debug, Clone, Copy)]
pub struct GithubCleanupAdapter {
    pub timeout: Duration,
}

impl CleanupForgePort for GithubCleanupAdapter {
    fn view_pull_request(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<CleanupPullRequest> {
        let output = execute_command(
            Command::new("gh").args([
                "pr",
                "view",
                &number.to_string(),
                "--repo",
                repository.as_str(),
                "--json",
                "state,baseRefName,headRefName,headRefOid,isCrossRepository,mergeCommit",
            ]),
            self.timeout,
        )
        .map_err(|error| {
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
        serde_json::from_str(&output.stdout).map_err(|_| "invalid_pull_request".to_owned())
    }
}
