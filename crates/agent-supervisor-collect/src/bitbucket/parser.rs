use std::fmt::Write as _;

use serde_json::Value;

use agent_supervisor_domain::{
    ActorId, CiConclusion, CiRun, CiStatus, Comment, CommitSha, ExternalId, Forge, NonEmptyText,
    PullRequestInput, PullRequestNumber, PullRequestState, PullRequestTask, RepositoryId,
    TaskState, Timestamp,
};

use super::{BitbucketEdition, BitbucketError};

const CLOUD_API_PREFIX: &str = "https://api.bitbucket.org/2.0";

fn invalid(field: &str) -> BitbucketError {
    BitbucketError::InvalidResponse(format!("missing or invalid {field}"))
}

pub(super) fn string<'a>(value: &'a Value, field: &str) -> Result<&'a str, BitbucketError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| invalid(field))
}

pub(super) fn integer(value: &Value, field: &str) -> Result<u64, BitbucketError> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .filter(|number| *number > 0)
        .ok_or_else(|| invalid(field))
}

fn nested<'a>(value: &'a Value, field: &str) -> Result<&'a Value, BitbucketError> {
    value
        .get(field)
        .filter(|value| value.is_object())
        .ok_or_else(|| invalid(field))
}

pub(super) fn encode(raw: &str) -> String {
    let mut encoded = String::new();
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

pub(super) fn cloud_next_path(
    expected_endpoint: &str,
    raw_next: &str,
) -> Result<String, BitbucketError> {
    let relative = raw_next
        .strip_prefix(CLOUD_API_PREFIX)
        .filter(|path| path.starts_with('/') && !path.starts_with("//"))
        .ok_or_else(|| {
            BitbucketError::InvalidResponse("untrusted Cloud pagination link".to_owned())
        })?;
    let (next_endpoint, next_query) = relative
        .split_once('?')
        .filter(|(_, query)| {
            !query.is_empty()
                && !query.bytes().any(|byte| {
                    byte.is_ascii_control()
                        || byte.is_ascii_whitespace()
                        || matches!(byte, b'#' | b'\\')
                })
        })
        .ok_or_else(|| {
            BitbucketError::InvalidResponse("invalid Cloud pagination query".to_owned())
        })?;
    if !same_cloud_endpoint(expected_endpoint, next_endpoint) {
        return Err(BitbucketError::InvalidResponse(
            "mismatched Cloud pagination endpoint".to_owned(),
        ));
    }
    Ok(format!("{expected_endpoint}?{next_query}"))
}

fn same_cloud_endpoint(expected: &str, actual: &str) -> bool {
    let mut expected_segments = expected.split('/');
    let mut actual_segments = actual.split('/');
    loop {
        match (expected_segments.next(), actual_segments.next()) {
            (None, None) => return true,
            (Some(exp), Some(act)) => {
                let (Some(exp_bytes), Some(act_bytes)) =
                    (percent_decode_segment(exp), percent_decode_segment(act))
                else {
                    return false;
                };
                if !exp_bytes.eq_ignore_ascii_case(&act_bytes) {
                    return false;
                }
            }
            (Some(_), None) | (None, Some(_)) => return false,
        }
    }
}

fn percent_decode_segment(segment: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = hex_nibble(bytes.next()?)?;
            let low = hex_nibble(bytes.next()?)?;
            decoded.push((high << 4) | low);
        } else {
            decoded.push(byte);
        }
    }
    Some(decoded)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn timestamp(
    value: &Value,
    field: &str,
    edition: BitbucketEdition,
) -> Result<Timestamp, BitbucketError> {
    match edition {
        BitbucketEdition::Cloud => {
            let raw = string(value, field)?;
            let canonical = raw
                .strip_suffix("+00:00")
                .map_or_else(|| raw.to_owned(), |prefix| format!("{prefix}Z"));
            Timestamp::parse(canonical).map_err(Into::into)
        }
        BitbucketEdition::DataCenter => {
            let millis = value
                .get(field)
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid(field))?;
            let base = agent_supervisor_domain::timestamp_from_unix_secs(millis.div_euclid(1000))
                .map_err(|error| BitbucketError::InvalidResponse(error.to_string()))?;
            let prefix = base.as_str().trim_end_matches('Z');
            Timestamp::parse(format!("{prefix}.{:03}Z", millis.rem_euclid(1000)))
                .map_err(Into::into)
        }
    }
}

fn actor(value: &Value, edition: BitbucketEdition) -> Result<ActorId, BitbucketError> {
    match edition {
        BitbucketEdition::Cloud => ActorId::parse(string(value, "uuid")?).map_err(Into::into),
        BitbucketEdition::DataCenter => {
            ActorId::parse(integer(value, "id")?.to_string()).map_err(Into::into)
        }
    }
}

fn is_abbreviated_cloud_sha(raw: &str) -> bool {
    (7..40).contains(&raw.len())
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

pub(super) fn cloud_commit_sha(
    value: &Value,
    expected_prefix: &str,
) -> Result<CommitSha, BitbucketError> {
    let sha = CommitSha::parse(string(value, "hash")?)?;
    if !sha.as_str().starts_with(expected_prefix) {
        return Err(BitbucketError::InvalidResponse(
            "resolved commit hash does not match abbreviated pull request hash".to_owned(),
        ));
    }
    Ok(sha)
}

pub(super) fn pull_request(
    repository: &RepositoryId,
    value: &Value,
    edition: BitbucketEdition,
    resolve_cloud_sha: impl FnOnce(&str) -> Result<CommitSha, BitbucketError>,
) -> Result<PullRequestInput, BitbucketError> {
    let (raw_head_sha, author, updated_at) = match edition {
        BitbucketEdition::Cloud => (
            string(nested(nested(value, "source")?, "commit")?, "hash")?,
            actor(nested(value, "author")?, edition)?,
            timestamp(value, "updated_on", edition)?,
        ),
        BitbucketEdition::DataCenter => (
            string(nested(value, "fromRef")?, "latestCommit")?,
            actor(nested(nested(value, "author")?, "user")?, edition)?,
            timestamp(value, "updatedDate", edition)?,
        ),
    };
    let state = match string(value, "state")? {
        "OPEN" => PullRequestState::Open,
        "MERGED" => PullRequestState::Merged,
        "DECLINED" | "SUPERSEDED" => PullRequestState::Closed,
        _ => return Err(invalid("pull request state")),
    };
    let is_draft = match value.get("draft") {
        None => false,
        Some(value) => value.as_bool().ok_or_else(|| invalid("draft"))?,
    };
    let number = PullRequestNumber::new(integer(value, "id")?)?;
    let title = NonEmptyText::parse(string(value, "title")?)?;
    let head_sha = match CommitSha::parse(raw_head_sha) {
        Ok(sha) => sha,
        Err(_) if edition == BitbucketEdition::Cloud && is_abbreviated_cloud_sha(raw_head_sha) => {
            resolve_cloud_sha(raw_head_sha)?
        }
        Err(error) => return Err(error.into()),
    };
    Ok(PullRequestInput {
        forge: Forge::Bitbucket,
        repository: repository.clone(),
        number,
        title,
        state,
        is_draft,
        head_sha,
        author,
        updated_at,
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })
}

fn ci_state(state: &str) -> Result<(CiStatus, Option<CiConclusion>), BitbucketError> {
    let conclusion = match state {
        "PENDING" | "QUEUED" => return Ok((CiStatus::Queued, None)),
        "INPROGRESS" | "IN_PROGRESS" | "RUNNING" => return Ok((CiStatus::InProgress, None)),
        "SUCCESSFUL" | "SUCCESS" => CiConclusion::Success,
        "FAILED" | "ERROR" => CiConclusion::Failure,
        "STOPPED" | "CANCELLED" => CiConclusion::Cancelled,
        "SKIPPED" => CiConclusion::Skipped,
        "PAUSED" | "HALTED" => CiConclusion::ActionRequired,
        _ => return Err(invalid(&format!("CI state {state}"))),
    };
    Ok((CiStatus::Completed, Some(conclusion)))
}

pub(super) fn commit_status(
    value: &Value,
    edition: BitbucketEdition,
) -> Result<CiRun, BitbucketError> {
    let key = string(value, "key")?;
    let state = string(value, "state")?;
    let updated = timestamp(
        value,
        match edition {
            BitbucketEdition::Cloud => "updated_on",
            BitbucketEdition::DataCenter => "dateAdded",
        },
        edition,
    )?;
    let (status, conclusion) = ci_state(state)?;
    CiRun::new(
        ExternalId::parse(format!(
            "status/{}/{}/{}",
            encode(key),
            encode(state),
            encode(updated.as_str())
        ))?,
        NonEmptyText::parse(key)?,
        1,
        status,
        conclusion,
        Some(updated),
    )
    .map_err(Into::into)
}

pub(super) fn comments(
    values: &[Value],
    edition: BitbucketEdition,
    output: &mut Vec<Comment>,
) -> Result<(), BitbucketError> {
    for value in values {
        match edition {
            BitbucketEdition::Cloud => {
                match value.get("deleted").and_then(Value::as_bool) {
                    Some(true) => continue,
                    Some(false) => {}
                    None => return Err(invalid("comment deleted flag")),
                }
                output.push(Comment::new(
                    ExternalId::parse(integer(value, "id")?.to_string())?,
                    actor(nested(value, "user")?, edition)?,
                    timestamp(value, "created_on", edition)?,
                    timestamp(value, "updated_on", edition)?,
                )?);
            }
            BitbucketEdition::DataCenter => {
                if string(value, "action")? == "COMMENTED" {
                    dc_comment(nested(value, "comment")?, output, 0)?;
                }
            }
        }
    }
    Ok(())
}

fn dc_comment(value: &Value, output: &mut Vec<Comment>, depth: u8) -> Result<(), BitbucketError> {
    if depth > 32 {
        return Err(invalid("comment nesting depth"));
    }
    output.push(Comment::new(
        ExternalId::parse(integer(value, "id")?.to_string())?,
        actor(nested(value, "author")?, BitbucketEdition::DataCenter)?,
        timestamp(value, "createdDate", BitbucketEdition::DataCenter)?,
        timestamp(value, "updatedDate", BitbucketEdition::DataCenter)?,
    )?);
    if let Some(replies) = value.get("comments") {
        for reply in replies
            .as_array()
            .ok_or_else(|| invalid("comment replies"))?
        {
            dc_comment(reply, output, depth + 1)?;
        }
    }
    Ok(())
}

pub(super) fn task(
    value: &Value,
    edition: BitbucketEdition,
) -> Result<PullRequestTask, BitbucketError> {
    let state = match (edition, string(value, "state")?) {
        (BitbucketEdition::Cloud, "UNRESOLVED") | (BitbucketEdition::DataCenter, "OPEN") => {
            TaskState::Open
        }
        (_, "RESOLVED") => TaskState::Resolved,
        _ => return Err(invalid("task state")),
    };
    let description = match edition {
        BitbucketEdition::Cloud => string(nested(value, "content")?, "raw")?,
        BitbucketEdition::DataCenter => string(value, "text")?,
    };
    Ok(PullRequestTask::new(
        ExternalId::parse(integer(value, "id")?.to_string())?,
        state,
        NonEmptyText::parse(description)?,
        Some(timestamp(
            value,
            match edition {
                BitbucketEdition::Cloud => "updated_on",
                BitbucketEdition::DataCenter => "updatedDate",
            },
            edition,
        )?),
    ))
}

pub(super) fn check_pipeline_head(value: &Value, head: &CommitSha) -> Result<(), BitbucketError> {
    let hash = string(nested(nested(value, "target")?, "commit")?, "hash")?;
    if CommitSha::parse(hash)? != *head {
        return Err(invalid("pipeline target commit"));
    }
    Ok(())
}

fn pipeline_state(value: &Value) -> Result<(CiStatus, Option<CiConclusion>), BitbucketError> {
    let state = nested(value, "state")?;
    let name = string(state, "name")?;
    if name == "COMPLETED" {
        let result = ci_state(string(nested(state, "result")?, "name")?)?;
        if result.0 != CiStatus::Completed {
            return Err(invalid("completed pipeline result"));
        }
        Ok(result)
    } else {
        ci_state(name)
    }
}

pub(super) fn pipeline(value: &Value, steps: &[Value]) -> Result<Vec<CiRun>, BitbucketError> {
    let uuid = string(value, "uuid")?;
    let build_number = integer(value, "build_number")?;
    let (status, conclusion) = pipeline_state(value)?;
    let created = timestamp(value, "created_on", BitbucketEdition::Cloud)?;
    let version = if status == CiStatus::Completed {
        let completed = timestamp(value, "completed_on", BitbucketEdition::Cloud)?;
        if completed.instant() < created.instant() {
            return Err(invalid("pipeline completion before creation"));
        }
        completed
    } else {
        created
    };
    let mut runs = vec![CiRun::new(
        ExternalId::parse(format!(
            "pipeline/{}/{}",
            encode(uuid),
            encode(version.as_str())
        ))?,
        NonEmptyText::parse(format!("Pipeline #{build_number}"))?,
        1,
        status,
        conclusion,
        Some(version),
    )?];
    for step in steps {
        let step_uuid = string(step, "uuid")?;
        let (status, conclusion) = pipeline_state(step)?;
        let started = step
            .get("started_on")
            .filter(|value| !value.is_null())
            .map(|_| timestamp(step, "started_on", BitbucketEdition::Cloud))
            .transpose()?;
        let attempt = match step.get("run_number") {
            None => 1,
            Some(_) => u32::try_from(integer(step, "run_number")?)
                .map_err(|_| invalid("step run_number"))?,
        };
        if status != CiStatus::Queued && started.is_none() {
            return Err(invalid("step started_on"));
        }
        let updated_at = if status == CiStatus::Completed {
            Some(timestamp(step, "completed_on", BitbucketEdition::Cloud)?)
        } else {
            started.clone()
        };
        if let (Some(started), Some(updated)) = (&started, &updated_at)
            && updated.instant() < started.instant()
        {
            return Err(invalid("step completion before start"));
        }
        let version = started
            .as_ref()
            .map_or_else(|| "queued".to_owned(), |time| encode(time.as_str()));
        let name = match step.get("name") {
            None | Some(Value::Null) => format!("Step {step_uuid}"),
            Some(value) => value
                .as_str()
                .ok_or_else(|| invalid("step name"))?
                .to_owned(),
        };
        runs.push(CiRun::new(
            ExternalId::parse(format!(
                "step/{}/{}/{version}",
                encode(uuid),
                encode(step_uuid)
            ))?,
            NonEmptyText::parse(name)?,
            attempt,
            status,
            conclusion,
            updated_at,
        )?);
    }
    Ok(runs)
}
