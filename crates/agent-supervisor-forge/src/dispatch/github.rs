use agent_supervisor_domain::RepositoryId;
use agent_supervisor_process::command::CommandRunner;
use serde_json::Value;

use crate::{
    Result, WithdrawReviewOutcome,
    review_withdrawal::{
        GITHUB_REVIEW_REQUESTS_SELECTION, parse_github_review_requests,
        withdraw_github_review_request,
    },
};

use super::{
    CheckRunEvidence, DispatchForgePort, DispatchIssue, DispatchPullRequest,
    DispatchReviewerAssignment, PullRequestReviewersSnapshot, string_or_u64,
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
    fn view_json(
        &self,
        resource: &str,
        repository: &RepositoryId,
        number: String,
        fields: &str,
    ) -> Result<Value> {
        self.commands.run(
            "gh",
            &[
                resource.to_owned(),
                "view".to_owned(),
                number,
                "--repo".to_owned(),
                repository.as_str().to_owned(),
                "--json".to_owned(),
                fields.to_owned(),
            ],
        )
    }
}

impl DispatchForgePort for GithubDispatchAdapter<'_> {
    fn view_pull_request(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<DispatchPullRequest> {
        let value = self.view_json(
            "pr",
            repository,
            number.to_string(),
            "number,title,body,url,headRefOid,headRefName,baseRefName,author",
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
        let value = self.view_json(
            "issue",
            repository,
            number.to_owned(),
            "number,title,body,url",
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
        let current = self.view_json("pr", repository, number.to_string(), "headRefOid")?;
        Ok(current
            .get("headRefOid")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    fn view_pull_request_reviewers(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<PullRequestReviewersSnapshot> {
        let (owner, name) = repository
            .as_str()
            .split_once('/')
            .ok_or("Invalid GitHub repository")?;
        let query = format!(
            "query($owner:String!,$name:String!,$number:Int!) {{ repository(owner:$owner,name:$name) {{ nameWithOwner pullRequest(number:$number) {{ headRefOid baseRefName state isDraft author {{ login }} {GITHUB_REVIEW_REQUESTS_SELECTION} }} }} }}"
        );
        let result = self.commands.run(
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
                format!("number={number}"),
            ],
        )?;
        if result.get("errors").is_some_and(|errors| {
            !errors.is_null() && errors.as_array().is_none_or(|a| !a.is_empty())
        }) {
            return Err("Incomplete GitHub reviewer evidence".into());
        }
        let repo_obj = result
            .pointer("/data/repository")
            .ok_or("Missing GitHub repository in reviewer recheck")?;
        if repo_obj
            .get("nameWithOwner")
            .and_then(Value::as_str)
            .is_none_or(|actual| !actual.eq_ignore_ascii_case(repository.as_str()))
        {
            return Err("GitHub repository identity mismatch during reviewer recheck".into());
        }
        let pr = repo_obj
            .get("pullRequest")
            .filter(|value| !value.is_null())
            .ok_or("Missing GitHub pull request in reviewer recheck")?;
        let reviewers = pr
            .get("reviewRequests")
            .and_then(|connection| parse_github_review_requests(connection).ok())
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| DispatchReviewerAssignment {
                        aliases: entry.aliases,
                        withdraw_login: entry.login,
                    })
                    .collect()
            });
        Ok(PullRequestReviewersSnapshot {
            head_ref_oid: pr
                .get("headRefOid")
                .and_then(Value::as_str)
                .map(str::to_owned),
            base_ref_name: pr
                .get("baseRefName")
                .and_then(Value::as_str)
                .map(str::to_owned),
            author: pr
                .pointer("/author/login")
                .and_then(Value::as_str)
                .map(str::to_owned),
            is_open: pr.get("state").and_then(Value::as_str) == Some("OPEN"),
            is_draft: pr.get("isDraft").and_then(Value::as_bool) != Some(false),
            reviewers,
        })
    }

    fn withdraw_review_request(
        &self,
        repository: &RepositoryId,
        number: u64,
        reviewer_login: &str,
    ) -> Result<WithdrawReviewOutcome> {
        withdraw_github_review_request(self.commands, repository.as_str(), number, reviewer_login)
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
