use agent_supervisor_domain::RepositoryId;
use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::Value;

use crate::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchPullRequest {
    pub number: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub url: Option<String>,
    pub head_ref_oid: Option<String>,
    pub head_ref_name: Option<String>,
    pub base_ref_name: Option<String>,
    pub author: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchIssue {
    pub title: Option<String>,
    pub body: Option<String>,
    pub body_text: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRunEvidence {
    pub head_sha: Option<String>,
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
    pub evidence: String,
}

pub trait DispatchForgePort {
    /// # Errors
    /// Returns an error if reading pull request details fails.
    fn view_pull_request(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<DispatchPullRequest>;

    /// # Errors
    /// Returns an error if reading issue details fails.
    fn view_issue(&self, repository: &RepositoryId, number: &str) -> Result<DispatchIssue>;

    /// # Errors
    /// Returns an error if reading the current pull request head fails.
    fn view_pull_request_head(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<Option<String>>;

    /// # Errors
    /// Returns an error if reading check-run evidence fails.
    fn view_check_run(&self, repository: &RepositoryId, check_id: &str)
    -> Result<CheckRunEvidence>;

    /// # Errors
    /// Returns an error if fetching failed CI job logs fails.
    fn view_failed_job_logs(&self, repository: &RepositoryId, job_id: u64) -> Result<String>;
}

pub struct GithubDispatchAdapter<'a> {
    pub commands: &'a dyn JsonCommandRunner,
}

fn string_or_u64(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_u64().map(|value| value.to_string()))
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

    fn view_failed_job_logs(&self, repository: &RepositoryId, job_id: u64) -> Result<String> {
        let logs = self.commands.run(
            "gh",
            &[
                "run".to_owned(),
                "view".to_owned(),
                "--repo".to_owned(),
                repository.as_str().to_owned(),
                "--job".to_owned(),
                job_id.to_string(),
                "--log-failed".to_owned(),
            ],
        )?;
        logs.as_str()
            .map(str::to_owned)
            .ok_or_else(|| "invalid CI job log response".to_owned())
    }
}
