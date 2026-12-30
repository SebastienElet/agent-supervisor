use std::{collections::BTreeSet, fmt::Write as _};

use agent_supervisor_domain::{CommitSha, PullRequestKey, PullRequestState, RepositoryId};
use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::Value;

use crate::Result;

use super::{ApprovedMergeQueueState, MergeQueueStatus};

const BITBUCKET_API_PREFIX: &str = "https://api.bitbucket.org/2.0";
const MAX_BITBUCKET_PAGES: usize = 20;

pub(super) fn inspect(
    commands: &dyn JsonCommandRunner,
    context: Option<&str>,
    pr: &PullRequestKey,
    head: &CommitSha,
    destination_branch: Option<&str>,
    reviewer: &str,
) -> Result<ApprovedMergeQueueState> {
    let root = format!("/repositories/{}", pr.repository());
    let value = bkt_get(
        commands,
        context,
        &format!("{root}/pullrequests/{}", pr.number()),
    )?;
    verify_bitbucket_repo(&value, pr.repository())?;
    let state = match value
        .get("state")
        .and_then(Value::as_str)
        .ok_or("Missing Bitbucket pull request state")?
    {
        "OPEN" => PullRequestState::Open,
        "MERGED" => PullRequestState::Merged,
        "DECLINED" | "SUPERSEDED" => PullRequestState::Closed,
        other => return Err(format!("Unknown Bitbucket pull request state `{other}`")),
    };
    let is_draft = match value.get("draft") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("Invalid Bitbucket pull request draft flag".to_owned()),
    };
    let raw_head = value
        .pointer("/source/commit/hash")
        .and_then(Value::as_str)
        .ok_or("Missing Bitbucket pull request head hash")?;
    let resolved_head = resolve_bitbucket_sha(commands, context, &root, raw_head)?;
    let head_matches = resolved_head == head.as_str();
    let approved_by_reviewer = bitbucket_approved_by_reviewer(&value, reviewer)?;
    let base_ref_name = value
        .pointer("/destination/branch/name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .or(destination_branch)
        .map(str::to_owned);
    let author = value
        .pointer("/author/uuid")
        .or_else(|| value.pointer("/author/nickname"))
        .or_else(|| value.pointer("/author/account_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if state != PullRequestState::Open || is_draft || !head_matches || !approved_by_reviewer {
        return Ok(ApprovedMergeQueueState {
            state,
            is_draft,
            head_matches,
            approved_by_reviewer,
            base_ref_name,
            author,
            queue: MergeQueueStatus::NotConfigured,
        });
    }
    match value.get("queued") {
        Some(Value::Bool(true)) => {
            return Ok(ApprovedMergeQueueState {
                state,
                is_draft,
                head_matches,
                approved_by_reviewer,
                base_ref_name,
                author,
                queue: MergeQueueStatus::Queued,
            });
        }
        None | Some(Value::Null | Value::Bool(false)) => {}
        Some(_) => return Err("Invalid Bitbucket pull request queued flag".to_owned()),
    }
    let Some(target_branch) = base_ref_name.as_deref() else {
        return Err("Missing Bitbucket pull request destination branch".to_owned());
    };
    let queue =
        bitbucket_merge_queue_status(commands, context, &root, target_branch, pr.number().get())?;
    Ok(ApprovedMergeQueueState {
        state,
        is_draft,
        head_matches,
        approved_by_reviewer,
        base_ref_name,
        author,
        queue,
    })
}

fn bitbucket_merge_queue_status(
    commands: &dyn JsonCommandRunner,
    context: Option<&str>,
    root: &str,
    target_branch: &str,
    pr_number: u64,
) -> Result<MergeQueueStatus> {
    let queues_path = format!("{root}/merge-queues");
    let initial = format!(
        "{queues_path}?target_branch={}&pagelen=100",
        percent_encode(target_branch)
    );
    let queues = bkt_list_pages(commands, context, &queues_path, &initial)?;
    let mut active_uuids = Vec::new();
    let mut draining_uuids = Vec::new();
    for queue in &queues {
        let state = queue
            .get("state")
            .and_then(Value::as_str)
            .ok_or("Missing Bitbucket merge queue state")?;
        let uuid = queue
            .get("uuid")
            .and_then(Value::as_str)
            .filter(|raw| !raw.trim().is_empty())
            .ok_or("Missing Bitbucket merge queue uuid")?;
        match state {
            "ACTIVE" => active_uuids.push(uuid.to_owned()),
            "DRAINING" => draining_uuids.push(uuid.to_owned()),
            "INACTIVE" => {}
            _ => return Err(format!("Unknown Bitbucket merge queue state `{state}`")),
        }
    }
    if active_uuids.is_empty() && draining_uuids.is_empty() {
        return Ok(MergeQueueStatus::NotConfigured);
    }
    let has_active = !active_uuids.is_empty();
    for uuid in active_uuids.into_iter().chain(draining_uuids) {
        let queue_path = format!("{root}/merge-queues/{}/queue", percent_encode(&uuid));
        let entries = bkt_list_pages(
            commands,
            context,
            &queue_path,
            &format!("{queue_path}?pagelen=100"),
        )?;
        for entry in entries {
            let queued_id = entry
                .pointer("/pullrequest/id")
                .and_then(Value::as_u64)
                .ok_or("Missing Bitbucket merge queue pull request id")?;
            if queued_id == pr_number {
                return Ok(MergeQueueStatus::Queued);
            }
        }
    }
    if has_active {
        Ok(MergeQueueStatus::OutsideQueue)
    } else {
        Err("Bitbucket merge queue is draining".to_owned())
    }
}

fn bitbucket_approved_by_reviewer(pr: &Value, reviewer: &str) -> Result<bool> {
    let participants = pr
        .get("participants")
        .and_then(Value::as_array)
        .ok_or("Missing Bitbucket pull request participants")?;
    let expected = reviewer.trim_matches(['{', '}']);
    for participant in participants {
        let Some(uuid) = participant.pointer("/user/uuid").and_then(Value::as_str) else {
            continue;
        };
        if !uuid.trim_matches(['{', '}']).eq_ignore_ascii_case(expected) {
            continue;
        }
        let state = participant.get("state").and_then(Value::as_str);
        if state == Some("changes_requested") {
            return Ok(false);
        }
        if participant.get("approved").and_then(Value::as_bool) == Some(true)
            || state == Some("approved")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn resolve_bitbucket_sha(
    commands: &dyn JsonCommandRunner,
    context: Option<&str>,
    root: &str,
    raw_hash: &str,
) -> Result<String> {
    if let Ok(sha) = CommitSha::parse(raw_hash) {
        return Ok(sha.as_str().to_owned());
    }
    if !CommitSha::is_abbreviated(raw_hash) {
        return Err(format!("invalid Bitbucket commit hash `{raw_hash}`"));
    }
    let commit = bkt_get(commands, context, &format!("{root}/commit/{raw_hash}"))?;
    let full = commit
        .get("hash")
        .and_then(Value::as_str)
        .ok_or("Bitbucket commit response omitted hash")?;
    let sha = CommitSha::parse(full).map_err(|err| err.to_string())?;
    if !sha.as_str().starts_with(raw_hash) {
        return Err("resolved Bitbucket commit hash does not match abbreviated hash".to_owned());
    }
    Ok(sha.as_str().to_owned())
}

fn verify_bitbucket_repo(value: &Value, repository: &RepositoryId) -> Result<()> {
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

fn bkt_get(commands: &dyn JsonCommandRunner, context: Option<&str>, path: &str) -> Result<Value> {
    let mut args = vec![
        "api".to_owned(),
        path.to_owned(),
        "--method".to_owned(),
        "GET".to_owned(),
    ];
    if let Some(context) = context {
        args.push("--context".to_owned());
        args.push(context.to_owned());
    }
    commands.run("bkt", &args)
}

fn bkt_list_pages(
    commands: &dyn JsonCommandRunner,
    context: Option<&str>,
    expected_endpoint: &str,
    initial_path: &str,
) -> Result<Vec<Value>> {
    let mut next = initial_path.to_owned();
    let mut seen = BTreeSet::from([next.clone()]);
    let mut all = Vec::new();
    for page_index in 0..MAX_BITBUCKET_PAGES {
        let page = bkt_get(commands, context, &next)?;
        let values = page
            .get("values")
            .and_then(Value::as_array)
            .ok_or("Missing Bitbucket values array")?;
        all.extend(values.iter().cloned());
        let Some(link) = page.get("next").filter(|value| !value.is_null()) else {
            return Ok(all);
        };
        let raw_next = link
            .as_str()
            .ok_or("Invalid Bitbucket pagination next link")?;
        let following = next_bitbucket_path(expected_endpoint, raw_next)?;
        if !seen.insert(following.clone()) {
            return Err("Repeated Bitbucket pagination link".to_owned());
        }
        if page_index + 1 == MAX_BITBUCKET_PAGES {
            return Err("Bitbucket merge queue pagination exceeded page limit".to_owned());
        }
        next = following;
    }
    Ok(all)
}

fn next_bitbucket_path(expected_endpoint: &str, raw_next: &str) -> Result<String> {
    let Some(relative) = raw_next
        .strip_prefix(BITBUCKET_API_PREFIX)
        .filter(|path| path.starts_with('/') && !path.starts_with("//"))
    else {
        return Err("Untrusted Bitbucket pagination link".to_owned());
    };
    let Some((actual_endpoint, query)) = relative.split_once('?').filter(|(_, query)| {
        !query.is_empty()
            && !query.bytes().any(|byte| {
                byte.is_ascii_control() || byte.is_ascii_whitespace() || b"#\\".contains(&byte)
            })
    }) else {
        return Err("Invalid Bitbucket pagination query".to_owned());
    };
    if !same_bitbucket_endpoint(expected_endpoint, actual_endpoint) {
        return Err("Mismatched Bitbucket pagination endpoint".to_owned());
    }
    Ok(format!("{expected_endpoint}?{query}"))
}

fn same_bitbucket_endpoint(expected: &str, actual: &str) -> bool {
    let Some(exp) = expected
        .split('/')
        .map(percent_decode)
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let Some(act) = actual
        .split('/')
        .map(percent_decode)
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    exp.len() == act.len() && exp.iter().zip(&act).all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn percent_encode(raw: &str) -> String {
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn percent_decode(segment: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = bytes
                .next()
                .and_then(|b| char::from(b).to_digit(16))
                .and_then(|d| u8::try_from(d).ok())?;
            let low = bytes
                .next()
                .and_then(|b| char::from(b).to_digit(16))
                .and_then(|d| u8::try_from(d).ok())?;
            decoded.push((high << 4) | low);
        } else {
            decoded.push(byte);
        }
    }
    Some(decoded)
}
