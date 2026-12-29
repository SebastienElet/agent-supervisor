use std::fmt::Write as _;

use serde_json::Value;

use agent_supervisor_domain::{ActorId, CommitSha, Timestamp};

pub(super) use super::parser_ci::{check_pipeline_head, commit_status, pipeline};
pub(super) use super::parser_discussion::{comments, task};
pub(super) use super::parser_pr::{
    cloud_count_is_zero, pull_request, pull_request_branch, pull_request_updated_at,
    requested_reviewers, reviewer_assignments,
};
use super::{BitbucketEdition, BitbucketError};

const CLOUD_API_PREFIX: &str = "https://api.bitbucket.org/2.0";

pub(super) struct EditionFields {
    pub(super) head_sha_path: &'static [&'static str],
    pub(super) head_sha_field: &'static str,
    pub(super) merge_commit_ptr: &'static str,
    pub(super) author_path: &'static [&'static str],
    pub(super) updated_at: &'static str,
    pub(super) created_at: &'static str,
    pub(super) commit_status_updated: &'static str,
    pub(super) source_branch_ptr: &'static str,
    pub(super) destination_branch_ptr: &'static str,
    pub(super) task_open_state: &'static str,
}

const CLOUD_FIELDS: EditionFields = EditionFields {
    head_sha_path: &["source", "commit"],
    head_sha_field: "hash",
    merge_commit_ptr: "/merge_commit/hash",
    author_path: &["author"],
    updated_at: "updated_on",
    created_at: "created_on",
    commit_status_updated: "updated_on",
    source_branch_ptr: "/source/branch/name",
    destination_branch_ptr: "/destination/branch/name",
    task_open_state: "UNRESOLVED",
};

const DATA_CENTER_FIELDS: EditionFields = EditionFields {
    head_sha_path: &["fromRef"],
    head_sha_field: "latestCommit",
    merge_commit_ptr: "/properties/mergeCommit/id",
    author_path: &["author", "user"],
    updated_at: "updatedDate",
    created_at: "createdDate",
    commit_status_updated: "dateAdded",
    source_branch_ptr: "/fromRef/displayId",
    destination_branch_ptr: "/toRef/displayId",
    task_open_state: "OPEN",
};

pub(super) const fn edition_fields(edition: BitbucketEdition) -> &'static EditionFields {
    match edition {
        BitbucketEdition::Cloud => &CLOUD_FIELDS,
        BitbucketEdition::DataCenter => &DATA_CENTER_FIELDS,
    }
}

pub(super) fn invalid(field: &str) -> BitbucketError {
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

pub(super) fn nested<'a>(value: &'a Value, field: &str) -> Result<&'a Value, BitbucketError> {
    value
        .get(field)
        .filter(|value| value.is_object())
        .ok_or_else(|| invalid(field))
}

pub(super) fn nested_path<'a>(
    mut value: &'a Value,
    path: &[&str],
) -> Result<&'a Value, BitbucketError> {
    for segment in path {
        value = nested(value, segment)?;
    }
    Ok(value)
}

pub(super) fn encode(raw: &str) -> String {
    let mut encoded = String::new();
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.".contains(&byte) {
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
    let Some(relative) = raw_next
        .strip_prefix(CLOUD_API_PREFIX)
        .filter(|path| path.starts_with('/') && !path.starts_with("//"))
    else {
        return Err(BitbucketError::InvalidResponse(
            "untrusted Cloud pagination link".to_owned(),
        ));
    };
    let Some((next_endpoint, next_query)) = relative.split_once('?').filter(|(_, query)| {
        !query.is_empty()
            && !query.bytes().any(|byte| {
                byte.is_ascii_control() || byte.is_ascii_whitespace() || b"#\\".contains(&byte)
            })
    }) else {
        return Err(BitbucketError::InvalidResponse(
            "invalid Cloud pagination query".to_owned(),
        ));
    };
    if !same_cloud_endpoint(expected_endpoint, next_endpoint) {
        return Err(BitbucketError::InvalidResponse(
            "mismatched Cloud pagination endpoint".to_owned(),
        ));
    }
    Ok(format!("{expected_endpoint}?{next_query}"))
}

fn same_cloud_endpoint(expected: &str, actual: &str) -> bool {
    let Some(exp) = expected
        .split('/')
        .map(percent_decode_segment)
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let Some(act) = actual
        .split('/')
        .map(percent_decode_segment)
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    exp.len() == act.len() && exp.iter().zip(&act).all(|(e, a)| e.eq_ignore_ascii_case(a))
}

fn percent_decode_segment(segment: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = bytes.next().and_then(hex_nibble)?;
            let low = bytes.next().and_then(hex_nibble)?;
            decoded.push((high << 4) | low);
        } else {
            decoded.push(byte);
        }
    }
    Some(decoded)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    char::from(byte)
        .to_digit(16)
        .and_then(|digit| u8::try_from(digit).ok())
}

pub(super) fn timestamp(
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
            let Some(millis) = value.get(field).and_then(Value::as_u64) else {
                return Err(invalid(field));
            };
            let base = agent_supervisor_domain::timestamp_from_unix_secs(millis.div_euclid(1000))
                .map_err(|error| BitbucketError::InvalidResponse(error.to_string()))?;
            let prefix = base.as_str().trim_end_matches('Z');
            Timestamp::parse(format!("{prefix}.{:03}Z", millis.rem_euclid(1000)))
                .map_err(Into::into)
        }
    }
}

pub(super) fn actor(value: &Value, edition: BitbucketEdition) -> Result<ActorId, BitbucketError> {
    match edition {
        BitbucketEdition::Cloud => ActorId::parse(string(value, "uuid")?).map_err(Into::into),
        BitbucketEdition::DataCenter => {
            ActorId::parse(integer(value, "id")?.to_string()).map_err(Into::into)
        }
    }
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
