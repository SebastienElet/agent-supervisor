use agent_supervisor_domain::RepositoryId;
use agent_supervisor_process::command::CommandRunner;
use serde_json::Value;

use crate::Result;

use super::{
    CheckRunEvidence, DispatchForgePort, DispatchIssue, DispatchPullRequest, string_or_u64,
};

const IN_PROGRESS_LOGS_ERROR: &str =
    "is still in progress; logs will be available when it is complete";

fn is_in_progress_run_logs_error(error: &str) -> bool {
    error.to_ascii_lowercase().contains(IN_PROGRESS_LOGS_ERROR)
}

pub struct GithubDispatchAdapter<'a> {
    pub commands: &'a dyn CommandRunner,
}

impl GithubDispatchAdapter<'_> {
    /// # Errors
    /// Returns an error when the forge cannot verify publication for this branch.
    pub fn branch_is_published(&self, repository: &RepositoryId, branch: &str) -> Result<bool> {
        let args = crate::cleanup::branch_pull_request_args(repository, branch)?.map(str::to_owned);
        let response = self.commands.run("gh", &args)?;
        let rows: Vec<crate::cleanup::CleanupPullRequestSummary> =
            serde_json::from_value(response).map_err(|_| "invalid_pull_request".to_owned())?;
        Ok(rows.iter().any(|row| {
            let pr = &row.pull_request;
            !pr.is_cross_repository
                && pr.head_ref_name == branch
                && matches!(pr.state.as_str(), "OPEN" | "MERGED")
        }))
    }
}

impl DispatchForgePort for GithubDispatchAdapter<'_> {
    fn view_pull_request(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<DispatchPullRequest> {
        let value = self.commands.run(
            "gh",
            &[
                "pr".to_owned(),
                "view".to_owned(),
                number.to_string(),
                "--repo".to_owned(),
                repository.as_str().to_owned(),
                "--json".to_owned(),
                "number,title,body,url,headRefOid,headRefName,baseRefName,author".to_owned(),
            ],
        )?;
        Ok(DispatchPullRequest {
            number: value.get("number").and_then(string_or_u64),
            title: value.get("title").and_then(string_or_u64),
            body: value.get("body").and_then(string_or_u64),
            url: value.get("url").and_then(string_or_u64),
            head_ref_oid: value
                .get("headRefOid")
                .and_then(Value::as_str)
                .map(str::to_owned),
            head_ref_name: value
                .get("headRefName")
                .and_then(Value::as_str)
                .map(str::to_owned),
            base_ref_name: value.get("baseRefName").and_then(string_or_u64),
            author: value
                .pointer("/author/login")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    fn view_issue(&self, repository: &RepositoryId, number: &str) -> Result<DispatchIssue> {
        let value = self.commands.run(
            "gh",
            &[
                "issue".to_owned(),
                "view".to_owned(),
                number.to_owned(),
                "--repo".to_owned(),
                repository.as_str().to_owned(),
                "--json".to_owned(),
                "number,title,body,url".to_owned(),
            ],
        )?;
        Ok(DispatchIssue {
            title: value.get("title").and_then(string_or_u64),
            body: value.get("body").and_then(string_or_u64),
            body_text: value.get("body").and_then(Value::as_str).map(str::to_owned),
            url: value.get("url").and_then(string_or_u64),
        })
    }

    fn view_pull_request_head(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<Option<String>> {
        let current = self.commands.run(
            "gh",
            &[
                "pr".to_owned(),
                "view".to_owned(),
                number.to_string(),
                "--repo".to_owned(),
                repository.as_str().to_owned(),
                "--json".to_owned(),
                "headRefOid".to_owned(),
            ],
        )?;
        Ok(current
            .get("headRefOid")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    fn view_check_run(
        &self,
        repository: &RepositoryId,
        _head_sha: &str,
        check_id: &str,
    ) -> Result<CheckRunEvidence> {
        let check = self.commands.run(
            "gh",
            &[
                "api".to_owned(),
                format!("repos/{repository}/check-runs/{check_id}"),
            ],
        )?;
        let evidence = ["title", "summary", "text"]
            .iter()
            .filter_map(|field| check.get("output")?.get(field)?.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Ok(CheckRunEvidence {
            key: check.get("name").and_then(Value::as_str).map(str::to_owned),
            head_sha: check
                .get("head_sha")
                .and_then(Value::as_str)
                .map(str::to_owned),
            status: check
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned),
            conclusion: check
                .get("conclusion")
                .and_then(Value::as_str)
                .map(str::to_owned),
            details_url: check
                .get("details_url")
                .and_then(Value::as_str)
                .map(str::to_owned),
            evidence,
        })
    }

    fn view_failed_check_logs(
        &self,
        repository: &RepositoryId,
        _check_id: &str,
        details_url: Option<&str>,
    ) -> Result<Option<String>> {
        let prefix = format!("https://github.com/{repository}/actions/runs/");
        let Some(job) = details_url
            .and_then(|url| url.strip_prefix(&prefix))
            .and_then(|suffix| suffix.split_once("/job/"))
            .and_then(|(_, job)| job.split(['?', '#', '/']).next())
            .and_then(|job| job.parse::<u64>().ok())
        else {
            return Ok(None);
        };
        match self.commands.run_text(
            "gh",
            &[
                "run".to_owned(),
                "view".to_owned(),
                "--repo".to_owned(),
                repository.as_str().to_owned(),
                "--job".to_owned(),
                job.to_string(),
                "--log-failed".to_owned(),
            ],
        ) {
            Ok(logs) => Ok(Some(logs)),
            Err(error) if is_in_progress_run_logs_error(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
