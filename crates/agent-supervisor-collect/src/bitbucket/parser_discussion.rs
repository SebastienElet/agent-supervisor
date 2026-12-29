use serde_json::Value;

use agent_supervisor_domain::{Comment, ExternalId, NonEmptyText, PullRequestTask, TaskState};

use super::{
    BitbucketEdition, BitbucketError,
    parser::{actor, edition_fields, integer, invalid, nested, string, timestamp},
};

pub(super) fn comments(
    values: &[Value],
    edition: BitbucketEdition,
    output: &mut Vec<Comment>,
) -> Result<(), BitbucketError> {
    let fields = edition_fields(edition);
    for value in values {
        match edition {
            BitbucketEdition::Cloud => {
                let Some(deleted) = value.get("deleted").and_then(Value::as_bool) else {
                    return Err(invalid("comment deleted flag"));
                };
                if deleted {
                    continue;
                }
                output.push(Comment::new(
                    ExternalId::parse(integer(value, "id")?.to_string())?,
                    actor(nested(value, "user")?, edition)?,
                    timestamp(value, fields.created_at, edition)?,
                    timestamp(value, fields.updated_at, edition)?,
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
    let fields = edition_fields(BitbucketEdition::DataCenter);
    output.push(Comment::new(
        ExternalId::parse(integer(value, "id")?.to_string())?,
        actor(nested(value, "author")?, BitbucketEdition::DataCenter)?,
        timestamp(value, fields.created_at, BitbucketEdition::DataCenter)?,
        timestamp(value, fields.updated_at, BitbucketEdition::DataCenter)?,
    )?);
    if let Some(replies) = value.get("comments") {
        let Some(replies) = replies.as_array() else {
            return Err(invalid("comment replies"));
        };
        for reply in replies {
            dc_comment(reply, output, depth + 1)?;
        }
    }
    Ok(())
}

pub(super) fn task(
    value: &Value,
    edition: BitbucketEdition,
) -> Result<PullRequestTask, BitbucketError> {
    let fields = edition_fields(edition);
    let raw_state = string(value, "state")?;
    let state = if raw_state == fields.task_open_state {
        TaskState::Open
    } else if raw_state == "RESOLVED" {
        TaskState::Resolved
    } else {
        return Err(invalid("task state"));
    };
    let description = match edition {
        BitbucketEdition::Cloud => string(nested(value, "content")?, "raw")?,
        BitbucketEdition::DataCenter => string(value, "text")?,
    };
    Ok(PullRequestTask::new(
        ExternalId::parse(integer(value, "id")?.to_string())?,
        state,
        NonEmptyText::parse(description)?,
        Some(timestamp(value, fields.updated_at, edition)?),
    ))
}
