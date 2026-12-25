use serde_json::Value;

use agent_supervisor_domain::{
    CiConclusion, CiRun, CiStatus, CommitSha, ExternalId, NonEmptyText, Timestamp,
};

use super::{
    BitbucketEdition, BitbucketError,
    parser::{encode, integer, invalid, nested, string, timestamp},
};

fn ci_state(state: &str) -> Result<(CiStatus, Option<CiConclusion>), BitbucketError> {
    let conclusion = match state {
        "PENDING" | "QUEUED" => return Ok((CiStatus::Queued, None)),
        "INPROGRESS" | "IN_PROGRESS" | "RUNNING" => return Ok((CiStatus::InProgress, None)),
        "SUCCESSFUL" | "SUCCESS" => CiConclusion::Success,
        "FAILED" | "ERROR" => CiConclusion::Failure,
        "STOPPED" | "CANCELLED" => CiConclusion::Cancelled,
        "SKIPPED" | "NOT_RUN" => CiConclusion::Skipped,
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

fn optional_cloud_timestamp(
    value: &Value,
    field: &str,
) -> Result<Option<Timestamp>, BitbucketError> {
    value
        .get(field)
        .filter(|entry| !entry.is_null())
        .map(|_| timestamp(value, field, BitbucketEdition::Cloud))
        .transpose()
}

pub(super) fn pipeline(value: &Value, steps: &[Value]) -> Result<Vec<CiRun>, BitbucketError> {
    let uuid = string(value, "uuid")?;
    let build_number = integer(value, "build_number")?;
    let (status, conclusion) = pipeline_state(value)?;
    let created = timestamp(value, "created_on", BitbucketEdition::Cloud)?;
    let version = if status == CiStatus::Completed {
        let completed = if conclusion == Some(CiConclusion::Skipped) {
            optional_cloud_timestamp(value, "completed_on")?
        } else {
            Some(timestamp(value, "completed_on", BitbucketEdition::Cloud)?)
        };
        if let Some(completed) = completed {
            if completed.instant() < created.instant() {
                return Err(invalid("pipeline completion before creation"));
            }
            completed
        } else {
            created
        }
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
        let started = optional_cloud_timestamp(step, "started_on")?;
        let attempt = match step.get("run_number") {
            None => 1,
            Some(_) => u32::try_from(integer(step, "run_number")?)
                .map_err(|_| invalid("step run_number"))?,
        };
        let is_skipped = conclusion == Some(CiConclusion::Skipped);
        if status != CiStatus::Queued && !is_skipped && started.is_none() {
            return Err(invalid("step started_on"));
        }
        let updated_at = if status == CiStatus::Completed {
            if is_skipped {
                optional_cloud_timestamp(step, "completed_on")?.or_else(|| started.clone())
            } else {
                Some(timestamp(step, "completed_on", BitbucketEdition::Cloud)?)
            }
        } else {
            started.clone()
        };
        if let (Some(started), Some(updated)) = (&started, &updated_at)
            && updated.instant() < started.instant()
        {
            return Err(invalid("step completion before start"));
        }
        let version = started.as_ref().map_or_else(
            || if is_skipped { "skipped" } else { "queued" }.to_owned(),
            |time| encode(time.as_str()),
        );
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
