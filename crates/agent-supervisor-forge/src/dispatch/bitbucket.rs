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

    fn api_json(&self, path: &str) -> Result<Value> {
        self.commands.run("bkt", &self.api_args(path))
    }

    fn api_text(&self, path: &str) -> Result<String> {
        let mut args = self.api_args(path);
        args.push("--header".to_owned());
        args.push("Accept: */*".to_owned());
        self.commands.run_text("bkt", &args)
    }

    fn resolve_commit_sha(&self, repository: &RepositoryId, raw_hash: &str) -> Result<String> {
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

    fn check_commit_status(
        &self,
        repository: &RepositoryId,
        head_sha: &str,
        encoded_key: &str,
    ) -> Result<CheckRunEvidence> {
        let commit = CommitSha::parse(head_sha)
            .map_err(|err| format!("invalid Bitbucket commit SHA for status lookup: {err}"))?;
        let key = percent_decode(encoded_key)
            .ok_or_else(|| format!("malformed Bitbucket status check key `{encoded_key}`"))?;
        let response = self.api_json(&format!(
            "/repositories/{repository}/commit/{commit}/statuses?pagelen=100"
        ))?;
        let values = response
            .get("values")
            .and_then(Value::as_array)
            .ok_or_else(|| "Bitbucket commit statuses response omitted values".to_owned())?;
        let Some(entry) = values
            .iter()
            .find(|item| item.get("key").and_then(Value::as_str) == Some(key.as_str()))
        else {
            return Ok(CheckRunEvidence {
                key: None,
                head_sha: Some(commit.as_str().to_owned()),
                status: None,
                conclusion: None,
                details_url: None,
                evidence: String::new(),
            });
        };
        let state_raw = entry
            .get("state")
            .and_then(Value::as_str)
            .ok_or_else(|| "Bitbucket commit status omitted state".to_owned())?;
        let (status, conclusion) = map_ci_state(state_raw)?;
        let resolved_head = match entry.pointer("/commit/hash").and_then(Value::as_str) {
            Some(raw) => self.resolve_commit_sha(repository, raw)?,
            None => commit.as_str().to_owned(),
        };
        let evidence = ["name", "description"]
            .iter()
            .filter_map(|field| entry.get(*field)?.as_str())
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        Ok(CheckRunEvidence {
            key: Some(key),
            head_sha: Some(resolved_head),
            status: Some(status.to_owned()),
            conclusion: conclusion.map(str::to_owned),
            details_url: entry.get("url").and_then(Value::as_str).map(str::to_owned),
            evidence,
        })
    }

    fn check_pipeline(
        &self,
        repository: &RepositoryId,
        pipeline_uuid: &str,
        step_uuid: Option<&str>,
    ) -> Result<CheckRunEvidence> {
        validate_path_segment(pipeline_uuid, "pipeline UUID")?;
        let pipeline = self.api_json(&format!(
            "/repositories/{repository}/pipelines/{pipeline_uuid}"
        ))?;
        let raw_hash = pipeline
            .pointer("/target/commit/hash")
            .and_then(Value::as_str)
            .ok_or_else(|| "Bitbucket pipeline omitted target commit hash".to_owned())?;
        let head_sha = self.resolve_commit_sha(repository, raw_hash)?;
        let target = if let Some(step_uuid) = step_uuid {
            validate_path_segment(step_uuid, "pipeline step UUID")?;
            self.api_json(&format!(
                "/repositories/{repository}/pipelines/{pipeline_uuid}/steps/{step_uuid}"
            ))?
        } else {
            pipeline
        };
        let (status, conclusion) = map_pipeline_state(&target)?;
        let evidence = collect_pipeline_evidence(&target);
        let details_url = target
            .pointer("/links/html/href")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(CheckRunEvidence {
            key: if step_uuid.is_some() {
                target
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                Some("pipeline".to_owned())
            },
            head_sha: Some(head_sha),
            status: Some(status.to_owned()),
            conclusion: conclusion.map(str::to_owned),
            details_url,
            evidence,
        })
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
        let head_ref_oid = match value.pointer("/source/commit/hash").and_then(Value::as_str) {
            Some(raw) => Some(self.resolve_commit_sha(repository, raw)?),
            None => None,
        };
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
        let author = value
            .pointer("/author/uuid")
            .or_else(|| value.pointer("/author/nickname"))
            .or_else(|| value.pointer("/author/account_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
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
            author,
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
        let author = value
            .pointer("/author/uuid")
            .or_else(|| value.pointer("/author/nickname"))
            .or_else(|| value.pointer("/author/account_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(PullRequestReviewersSnapshot {
            head_ref_oid,
            base_ref_name: value
                .pointer("/destination/branch/name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            author,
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
        let parts: Vec<&str> = check_id.split('/').collect();
        match parts.as_slice() {
            ["status", encoded_key, _, _] => {
                self.check_commit_status(repository, head_sha, encoded_key)
            }
            ["pipeline", pipeline_uuid, _] => self.check_pipeline(repository, pipeline_uuid, None),
            ["step", pipeline_uuid, step_uuid, _] => {
                self.check_pipeline(repository, pipeline_uuid, Some(step_uuid))
            }
            _ => Err(format!("unsupported Bitbucket CI check ID `{check_id}`")),
        }
    }

    fn view_failed_check_logs(
        &self,
        repository: &RepositoryId,
        check_id: &str,
        _details_url: Option<&str>,
    ) -> Result<Option<String>> {
        let parts: Vec<&str> = check_id.split('/').collect();
        let ["step", pipeline_uuid, step_uuid, _] = parts.as_slice() else {
            return Ok(None);
        };
        validate_path_segment(pipeline_uuid, "pipeline UUID")?;
        validate_path_segment(step_uuid, "pipeline step UUID")?;
        let logs = self.api_text(&format!(
            "/repositories/{repository}/pipelines/{pipeline_uuid}/steps/{step_uuid}/log"
        ))?;
        Ok(Some(logs))
    }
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

fn validate_path_segment(segment: &str, label: &str) -> Result<()> {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'%'))
    {
        return Err(format!("invalid Bitbucket {label} `{segment}`"));
    }
    Ok(())
}

fn map_pipeline_state(value: &Value) -> Result<(&'static str, Option<&'static str>)> {
    let state = value
        .get("state")
        .filter(|entry| entry.is_object())
        .ok_or_else(|| "Bitbucket pipeline omitted state".to_owned())?;
    let name = state
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "Bitbucket pipeline omitted state.name".to_owned())?;
    if name == "COMPLETED" {
        let result = state
            .pointer("/result/name")
            .and_then(Value::as_str)
            .ok_or_else(|| "completed Bitbucket pipeline omitted state.result.name".to_owned())?;
        let mapped = map_ci_state(result)?;
        if mapped.0 != "completed" {
            return Err(format!(
                "unexpected completed Bitbucket CI result `{result}`"
            ));
        }
        Ok(mapped)
    } else {
        map_ci_state(name)
    }
}

fn map_ci_state(state: &str) -> Result<(&'static str, Option<&'static str>)> {
    match state {
        "PENDING" | "QUEUED" => Ok(("queued", None)),
        "INPROGRESS" | "IN_PROGRESS" | "RUNNING" => Ok(("in_progress", None)),
        "SUCCESSFUL" | "SUCCESS" => Ok(("completed", Some("success"))),
        "FAILED" | "ERROR" => Ok(("completed", Some("failure"))),
        "STOPPED" | "CANCELLED" => Ok(("completed", Some("cancelled"))),
        "SKIPPED" | "NOT_RUN" => Ok(("completed", Some("skipped"))),
        "PAUSED" | "HALTED" => Ok(("completed", Some("action_required"))),
        other => Err(format!("unknown Bitbucket CI state `{other}`")),
    }
}

fn collect_pipeline_evidence(value: &Value) -> String {
    [
        value.get("name").and_then(Value::as_str),
        value.get("description").and_then(Value::as_str),
        value.pointer("/error/message").and_then(Value::as_str),
        value
            .pointer("/state/result/error/message")
            .and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .filter(|text| !text.trim().is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

fn percent_decode(raw: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(raw.len());
    let mut iter = raw.bytes();
    while let Some(byte) = iter.next() {
        if byte == b'%' {
            let high = hex_nibble(iter.next()?)?;
            let low = hex_nibble(iter.next()?)?;
            bytes.push((high << 4) | low);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
