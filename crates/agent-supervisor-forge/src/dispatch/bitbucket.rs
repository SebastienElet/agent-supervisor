mod ci;

use agent_supervisor_domain::{CommitSha, RepositoryId};
use agent_supervisor_process::command::CommandRunner;
use serde_json::Value;

use crate::{Result, WithdrawReviewOutcome};

use super::{
    CheckRunEvidence, DispatchForgePort, DispatchIssue, DispatchPullRequest,
    DispatchReviewerAssignment, PullRequestReviewersSnapshot, string_or_u64,
};

pub struct BitbucketDispatchAdapter<'a> {
    pub commands: &'a dyn CommandRunner,
    pub context: Option<&'a str>,
}

impl BitbucketDispatchAdapter<'_> {
    fn api_args(&self, path: &str) -> Vec<String> {
        let mut args = vec![
            "api".to_owned(),
            path.to_owned(),
            "--method".to_owned(),
            "GET".to_owned(),
        ];
        if let Some(context) = self.context {
            args.push("--context".to_owned());
            args.push(context.to_owned());
        }
        args
    }

    pub(super) fn api_json(&self, path: &str) -> Result<Value> {
        self.commands.run("bkt", &self.api_args(path))
    }

    pub(super) fn api_text(&self, path: &str) -> Result<String> {
        let mut args = self.api_args(path);
        args.push("--header".to_owned());
        args.push("Accept: */*".to_owned());
        self.commands.run_text("bkt", &args)
    }

    pub(super) fn resolve_commit_sha(
        &self,
        repository: &RepositoryId,
        raw_hash: &str,
    ) -> Result<String> {
        if let Ok(sha) = CommitSha::parse(raw_hash) {
            return Ok(sha.as_str().to_owned());
        }
        if !CommitSha::is_abbreviated(raw_hash) {
            return Err(format!("invalid Bitbucket commit hash `{raw_hash}`"));
        }
        let commit = self.api_json(&format!("/repositories/{repository}/commit/{raw_hash}"))?;
        let full = commit
            .get("hash")
            .and_then(Value::as_str)
            .ok_or_else(|| "Bitbucket commit response omitted hash".to_owned())?;
        let sha = CommitSha::parse(full).map_err(|err| err.to_string())?;
        if !sha.as_str().starts_with(raw_hash) {
            return Err(
                "resolved Bitbucket commit hash does not match abbreviated hash".to_owned(),
            );
        }
        Ok(sha.as_str().to_owned())
    }
}

impl DispatchForgePort for BitbucketDispatchAdapter<'_> {
    fn view_pull_request(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<DispatchPullRequest> {
        let value = self.api_json(&format!("/repositories/{repository}/pullrequests/{number}"))?;
        verify_destination_repository(&value, repository)?;
        let head_ref_oid = value
            .pointer("/source/commit/hash")
            .and_then(Value::as_str)
            .map(|raw| self.resolve_commit_sha(repository, raw))
            .transpose()?;
        let body = value
            .get("description")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/summary/raw").and_then(Value::as_str))
            .map(str::to_owned);
        let url = value
            .pointer("/links/html/href")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                Some(format!(
                    "https://bitbucket.org/{repository}/pull-requests/{number}"
                ))
            });
        Ok(DispatchPullRequest {
            number: value.get("id").and_then(string_or_u64),
            title: value.get("title").and_then(string_or_u64),
            body,
            url,
            head_ref_oid,
            head_ref_name: value
                .pointer("/source/branch/name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            base_ref_name: value
                .pointer("/destination/branch/name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            author: extract_author(&value),
        })
    }

    fn view_issue(&self, _repository: &RepositoryId, _number: &str) -> Result<DispatchIssue> {
        Err(
            "Bitbucket repositories do not support native issue dispatch; use a configured tracker such as Linear"
                .to_owned(),
        )
    }

    fn view_pull_request_head(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<Option<String>> {
        let value = self.api_json(&format!("/repositories/{repository}/pullrequests/{number}"))?;
        verify_destination_repository(&value, repository)?;
        value
            .pointer("/source/commit/hash")
            .and_then(Value::as_str)
            .map(|raw| self.resolve_commit_sha(repository, raw))
            .transpose()
    }

    fn view_pull_request_reviewers(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<PullRequestReviewersSnapshot> {
        let value = self.api_json(&format!("/repositories/{repository}/pullrequests/{number}"))?;
        verify_destination_repository(&value, repository)?;
        let head_ref_oid = value
            .pointer("/source/commit/hash")
            .and_then(Value::as_str)
            .map(|raw| self.resolve_commit_sha(repository, raw))
            .transpose()?;
        let reviewers = value
            .get("reviewers")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .map(|entry| {
                        let uuid = entry
                            .get("uuid")
                            .and_then(Value::as_str)
                            .filter(|raw| !raw.trim().is_empty())?;
                        Some(DispatchReviewerAssignment {
                            aliases: vec![uuid.to_owned()],
                            withdraw_login: None,
                        })
                    })
                    .collect::<Option<Vec<_>>>()
            });
        Ok(PullRequestReviewersSnapshot {
            head_ref_oid,
            base_ref_name: value
                .pointer("/destination/branch/name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            author: extract_author(&value),
            is_open: value.get("state").and_then(Value::as_str) == Some("OPEN"),
            is_draft: value.get("draft").and_then(Value::as_bool) == Some(true),
            reviewers,
        })
    }

    fn withdraw_review_request(
        &self,
        _repository: &RepositoryId,
        _number: u64,
        _reviewer_login: &str,
    ) -> Result<WithdrawReviewOutcome> {
        // Bitbucket Cloud PR updates (PUT /repositories/{workspace}/{repo_slug}/pullrequests/{id})
        // replace the full reviewers list without a single-reviewer DELETE or concurrency precondition.
        Ok(WithdrawReviewOutcome::Unsupported)
    }

    fn view_check_run(
        &self,
        repository: &RepositoryId,
        head_sha: &str,
        check_id: &str,
    ) -> Result<CheckRunEvidence> {
        self.view_check_run_impl(repository, head_sha, check_id)
    }

    fn view_failed_check_logs(
        &self,
        repository: &RepositoryId,
        check_id: &str,
        _details_url: Option<&str>,
    ) -> Result<Option<String>> {
        self.view_failed_check_logs_impl(repository, check_id)
    }
}

fn extract_author(value: &Value) -> Option<String> {
    value
        .pointer("/author/uuid")
        .or_else(|| value.pointer("/author/nickname"))
        .or_else(|| value.pointer("/author/account_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn verify_destination_repository(value: &Value, repository: &RepositoryId) -> Result<()> {
    if let Some(full_name) = value
        .pointer("/destination/repository/full_name")
        .and_then(Value::as_str)
        && !full_name.eq_ignore_ascii_case(repository.as_str())
    {
        return Err(format!(
            "Bitbucket pull request repository mismatch: expected `{repository}`, found `{full_name}`"
        ));
    }
    Ok(())
}
