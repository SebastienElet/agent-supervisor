use std::borrow::Cow;

use serde_json::Value;

use agent_supervisor_domain::{
    CiConclusion, CiRun, CiStatus, CommitSha, ExternalId, NonEmptyText, Timestamp,
};

use super::{
    BitbucketEdition, BitbucketError,
    parser::{edition_fields, encode, integer, invalid, nested, nested_path, string, timestamp},
};

const CI_STATES: &[(&str, CiStatus, Option<CiConclusion>)] = &[
    ("PENDING", CiStatus::Queued, None),
    ("QUEUED", CiStatus::Queued, None),
    ("INPROGRESS", CiStatus::InProgress, None),
    ("IN_PROGRESS", CiStatus::InProgress, None),
    ("RUNNING", CiStatus::InProgress, None),
    (
        "SUCCESSFUL",
        CiStatus::Completed,
        Some(CiConclusion::Success),
    ),
    ("SUCCESS", CiStatus::Completed, Some(CiConclusion::Success)),
    ("FAILED", CiStatus::Completed, Some(CiConclusion::Failure)),
    ("ERROR", CiStatus::Completed, Some(CiConclusion::Failure)),
    (
        "STOPPED",
        CiStatus::Completed,
        Some(CiConclusion::Cancelled),
    ),
    (
        "CANCELLED",
        CiStatus::Completed,
        Some(CiConclusion::Cancelled),
    ),
    ("SKIPPED", CiStatus::Completed, Some(CiConclusion::Skipped)),
    ("NOT_RUN", CiStatus::Completed, Some(CiConclusion::Skipped)),
    (
        "PAUSED",
        CiStatus::Completed,
        Some(CiConclusion::ActionRequired),
    ),
    (
        "HALTED",
        CiStatus::Completed,
        Some(CiConclusion::ActionRequired),
    ),
];

fn ci_state(state: &str) -> Result<(CiStatus, Option<CiConclusion>), BitbucketError> {
    let Some(&(_, status, conclusion)) = CI_STATES.iter().find(|(raw, _, _)| *raw == state) else {
        return Err(invalid(&format!("CI state {state}")));
    };
    Ok((status, conclusion))
}

fn build_ci_run(
    id: String,
    name: impl Into<String>,
    attempt: u32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    updated_at: Option<Timestamp>,
) -> Result<CiRun, BitbucketError> {
    CiRun::new(
        ExternalId::parse(id)?,
        NonEmptyText::parse(name.into())?,
        attempt,
        status,
        conclusion,
        updated_at,
    )
    .map_err(Into::into)
}

pub(super) fn commit_status(
    value: &Value,
    edition: BitbucketEdition,
) -> Result<CiRun, BitbucketError> {
    let key = string(value, "key")?;
    let state = string(value, "state")?;
    let updated = timestamp(
        value,
        edition_fields(edition).commit_status_updated,
        edition,
    )?;
    let (status, conclusion) = ci_state(state)?;
    build_ci_run(
        format!(
            "status/{}/{}/{}",
            encode(key),
            encode(state),
            encode(updated.as_str())
        ),
        key,
        1,
        status,
        conclusion,
        Some(updated),
    )
}

pub(super) fn check_pipeline_head(value: &Value, head: &CommitSha) -> Result<(), BitbucketError> {
    let hash = string(nested_path(value, &["target", "commit"])?, "hash")?;
    if CommitSha::parse(hash)? != *head {
        return Err(invalid("pipeline target commit"));
    }
    Ok(())
}

fn pipeline_state(value: &Value) -> Result<(CiStatus, Option<CiConclusion>), BitbucketError> {
    let state = nested(value, "state")?;
    let name = string(state, "name")?;
    if name != "COMPLETED" {
        return ci_state(name);
    }
    let result = ci_state(string(nested(state, "result")?, "name")?)?;
    if result.0 != CiStatus::Completed {
        return Err(invalid("completed pipeline result"));
    }
    Ok(result)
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

fn resolve_updated_at(
    value: &Value,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    start: Option<&Timestamp>,
    order_error: &str,
) -> Result<Option<Timestamp>, BitbucketError> {
    let fallback = start.cloned();
    let updated = if status == CiStatus::Completed {
        if conclusion == Some(CiConclusion::Skipped) {
            optional_cloud_timestamp(value, "completed_on")?.or(fallback)
        } else {
            Some(timestamp(value, "completed_on", BitbucketEdition::Cloud)?)
        }
    } else {
        fallback
    };
    if let (Some(start), Some(updated)) = (start, &updated)
        && updated.instant() < start.instant()
    {
        return Err(invalid(order_error));
    }
    Ok(updated)
}

fn parse_step(pipeline_uuid: &str, step: &Value) -> Result<CiRun, BitbucketError> {
    let step_uuid = string(step, "uuid")?;
    let (status, conclusion) = pipeline_state(step)?;
    let started = optional_cloud_timestamp(step, "started_on")?;
    let attempt = step
        .get("run_number")
        .map(|_| {
            integer(step, "run_number")
                .and_then(|num| u32::try_from(num).map_err(|_| invalid("step run_number")))
        })
        .transpose()?
        .unwrap_or(1);
    let is_skipped = conclusion == Some(CiConclusion::Skipped);
    if status != CiStatus::Queued && !is_skipped && started.is_none() {
        return Err(invalid("step started_on"));
    }
    let updated_at = resolve_updated_at(
        step,
        status,
        conclusion,
        started.as_ref(),
        "step completion before start",
    )?;
    let fallback = if is_skipped { "skipped" } else { "queued" };
    let version = started.as_ref().map_or(Cow::Borrowed(fallback), |time| {
        Cow::Owned(encode(time.as_str()))
    });
    let name = match step.get("name").filter(|entry| !entry.is_null()) {
        None => format!("Step {step_uuid}"),
        Some(entry) => {
            let Some(name) = entry.as_str() else {
                return Err(invalid("step name"));
            };
            name.to_owned()
        }
    };
    build_ci_run(
        format!(
            "step/{}/{}/{version}",
            encode(pipeline_uuid),
            encode(step_uuid)
        ),
        name,
        attempt,
        status,
        conclusion,
        updated_at,
    )
}

pub(super) fn pipeline(value: &Value, steps: &[Value]) -> Result<Vec<CiRun>, BitbucketError> {
    let uuid = string(value, "uuid")?;
    let build_number = integer(value, "build_number")?;
    let (status, conclusion) = pipeline_state(value)?;
    let created = timestamp(value, "created_on", BitbucketEdition::Cloud)?;
    let version = resolve_updated_at(
        value,
        status,
        conclusion,
        Some(&created),
        "pipeline completion before creation",
    )?
    .unwrap_or(created);
    let mut runs = vec![build_ci_run(
        format!("pipeline/{}/{}", encode(uuid), encode(version.as_str())),
        format!("Pipeline #{build_number}"),
        1,
        status,
        conclusion,
        Some(version),
    )?];
    let step_runs = steps
        .iter()
        .map(|step| parse_step(uuid, step))
        .collect::<Result<Vec<_>, _>>()?;
    runs.extend(step_runs);
    Ok(runs)
}
