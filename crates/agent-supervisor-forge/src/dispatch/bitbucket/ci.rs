use agent_supervisor_domain::{CommitSha, RepositoryId};
use serde_json::Value;

use crate::Result;

use super::BitbucketDispatchAdapter;
use crate::dispatch::CheckRunEvidence;

const CI_STATE_MAP: &[(&str, &str, Option<&str>)] = &[
    ("PENDING", "queued", None),
    ("QUEUED", "queued", None),
    ("INPROGRESS", "in_progress", None),
    ("IN_PROGRESS", "in_progress", None),
    ("RUNNING", "in_progress", None),
    ("SUCCESSFUL", "completed", Some("success")),
    ("SUCCESS", "completed", Some("success")),
    ("FAILED", "completed", Some("failure")),
    ("ERROR", "completed", Some("failure")),
    ("STOPPED", "completed", Some("cancelled")),
    ("CANCELLED", "completed", Some("cancelled")),
    ("SKIPPED", "completed", Some("skipped")),
    ("NOT_RUN", "completed", Some("skipped")),
    ("PAUSED", "completed", Some("action_required")),
    ("HALTED", "completed", Some("action_required")),
];

impl BitbucketDispatchAdapter<'_> {
    pub(super) fn view_check_run_impl(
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

    pub(super) fn view_failed_check_logs_impl(
        &self,
        repository: &RepositoryId,
        check_id: &str,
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

    fn check_commit_status(
        &self,
        repository: &RepositoryId,
        head_sha: &str,
        encoded_key: &str,
    ) -> Result<CheckRunEvidence> {
        let commit = CommitSha::parse(head_sha)
            .map_err(|err| format!("invalid Bitbucket commit SHA for status lookup: {err}"))?;
        let Some(key) = percent_decode(encoded_key) else {
            return Err(format!(
                "malformed Bitbucket status check key `{encoded_key}`"
            ));
        };
        let response = self.api_json(&format!(
            "/repositories/{repository}/commit/{commit}/statuses?pagelen=100"
        ))?;
        let values = response
            .get("values")
            .and_then(Value::as_array)
            .ok_or("Bitbucket commit statuses response omitted values")?;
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
            .ok_or("Bitbucket commit status omitted state")?;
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
            .ok_or("Bitbucket pipeline omitted target commit hash")?;
        let head_sha = self.resolve_commit_sha(repository, raw_hash)?;
        let (target, key) = match step_uuid {
            Some(step_uuid) => {
                validate_path_segment(step_uuid, "pipeline step UUID")?;
                let step = self.api_json(&format!(
                    "/repositories/{repository}/pipelines/{pipeline_uuid}/steps/{step_uuid}"
                ))?;
                let key = step.get("name").and_then(Value::as_str).map(str::to_owned);
                (step, key)
            }
            None => (pipeline, Some("pipeline".to_owned())),
        };
        let (status, conclusion) = map_pipeline_state(&target)?;
        let evidence = collect_pipeline_evidence(&target);
        let details_url = target
            .pointer("/links/html/href")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(CheckRunEvidence {
            key,
            head_sha: Some(head_sha),
            status: Some(status.to_owned()),
            conclusion: conclusion.map(str::to_owned),
            details_url,
            evidence,
        })
    }
}

fn validate_path_segment(segment: &str, label: &str) -> Result<()> {
    let valid_chars = segment
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.%".contains(&byte));
    if ["", ".", ".."].contains(&segment) || !valid_chars {
        return Err(format!("invalid Bitbucket {label} `{segment}`"));
    }
    Ok(())
}

fn map_pipeline_state(value: &Value) -> Result<(&'static str, Option<&'static str>)> {
    let state = value
        .get("state")
        .filter(|entry| entry.is_object())
        .ok_or("Bitbucket pipeline omitted state")?;
    let name = state
        .get("name")
        .and_then(Value::as_str)
        .ok_or("Bitbucket pipeline omitted state.name")?;
    if name != "COMPLETED" {
        return map_ci_state(name);
    }
    let result = state
        .pointer("/result/name")
        .and_then(Value::as_str)
        .ok_or("completed Bitbucket pipeline omitted state.result.name")?;
    let mapped = map_ci_state(result)?;
    if mapped.0 != "completed" {
        return Err(format!(
            "unexpected completed Bitbucket CI result `{result}`"
        ));
    }
    Ok(mapped)
}

fn map_ci_state(state: &str) -> Result<(&'static str, Option<&'static str>)> {
    let Some((_, status, conclusion)) = CI_STATE_MAP.iter().find(|(raw, _, _)| *raw == state)
    else {
        return Err(format!("unknown Bitbucket CI state `{state}`"));
    };
    Ok((*status, *conclusion))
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
            let high = u8::try_from(char::from(iter.next()?).to_digit(16)?).ok()?;
            let low = u8::try_from(char::from(iter.next()?).to_digit(16)?).ok()?;
            bytes.push((high << 4) | low);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}
