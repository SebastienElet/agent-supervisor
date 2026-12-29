use std::error::Error;

use agent_supervisor_collect::{
    bitbucket::{BitbucketConfig, digest_bitbucket},
    linear::parse_response as parse_linear_response,
};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, PartialError,
    RepositoryId, SCHEMA_VERSION, Timestamp,
};
use serde_json::{Value, json};

use super::{FULL_SHA, PIPELINE_UUID, REPO, SHORT_SHA, STEP_UUID, StubBktTransport};

pub(super) fn bitbucket_responses_json(
    step_state: &str,
    status_state: &str,
    comment_count: usize,
) -> Value {
    let mut comments = vec![json!({
        "id": 9001,
        "user": {"uuid": "{bob}"},
        "created_on": "2026-12-16T10:00:00+00:00",
        "updated_on": "2026-12-16T10:00:01+00:00",
        "deleted": false
    })];
    if comment_count > 1 {
        comments.push(json!({
            "id": 9002,
            "user": {"uuid": "{reviewer}"},
            "created_on": "2026-12-16T11:05:00+00:00",
            "updated_on": "2026-12-16T11:05:00+00:00",
            "deleted": false
        }));
    }
    json!({
        "/repositories/acme-corp/service/pullrequests?state=OPEN&pagelen=50": {
            "values": [{
                "id": 42,
                "title": "Fix billing pipeline",
                "state": "OPEN",
                "draft": false,
                "source": {"commit": {"hash": SHORT_SHA}},
                "author": {"uuid": "{work-bot}"},
                "updated_on": "2026-12-16T11:00:00+00:00"
            }]
        },
        "/repositories/acme-corp/service/commit/a1b2c3d4e5f6": {
            "type": "commit",
            "hash": FULL_SHA
        },
        "/repositories/acme-corp/service/commit/a1b2c3d4e5f60123456789abcdef0123456789ab/statuses?pagelen=100": {
            "values": [{
                "key": "tests:unit",
                "state": status_state,
                "updated_on": "2026-12-16T11:01:00+00:00",
                "name": "Unit tests"
            }]
        },
        "/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100": {
            "values": comments
        },
        "/repositories/acme-corp/service/pullrequests/42/tasks?pagelen=100": {
            "values": []
        },
        "/repositories/acme-corp/service/pipelines?target.commit.hash=a1b2c3d4e5f60123456789abcdef0123456789ab&pagelen=100": {
            "values": [{
                "uuid": PIPELINE_UUID,
                "build_number": 9,
                "target": {"commit": {"hash": FULL_SHA}},
                "state": {"name": "COMPLETED", "result": {"name": step_state}},
                "created_on": "2026-12-16T10:30:00+00:00",
                "completed_on": "2026-12-16T11:01:00+00:00"
            }]
        },
        "/repositories/acme-corp/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps?pagelen=100": {
            "values": [{
                "uuid": STEP_UUID,
                "name": "Cargo check",
                "run_number": 1,
                "state": {"name": "COMPLETED", "result": {"name": step_state}},
                "started_on": "2026-12-16T10:30:00+00:00",
                "completed_on": "2026-12-16T11:01:00+00:00"
            }]
        }
    })
}

pub(super) fn bitbucket_snapshot(
    step_state: &str,
    status_state: &str,
    comment_count: usize,
    now: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let responses = bitbucket_responses_json(step_state, status_state, comment_count);
    let config = BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?;
    Ok(digest_bitbucket(
        &config,
        None,
        now,
        &StubBktTransport(responses),
    )?)
}

pub(super) fn bitbucket_review_snapshot(
    step_state: &str,
    status_state: &str,
    comment_count: usize,
    now: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let mut snapshot = serde_json::to_value(bitbucket_snapshot(
        step_state,
        status_state,
        comment_count,
        now,
    )?)?;
    let pr = snapshot
        .pointer_mut("/pull_requests/0")
        .ok_or("PR fixture")?;
    pr["review_viewer"] = json!("{reader}");
    pr["requested_reviewers"] = json!(["{reader}"]);
    Ok(serde_json::from_value(snapshot)?)
}

pub(super) fn linear_response_body_with_comments(comment_count: usize) -> String {
    let conn = |nodes| json!({"nodes": nodes, "pageInfo": {"hasNextPage": false}});
    let mut comments = Vec::new();
    if comment_count > 0 {
        comments.push(json!({
            "id": "comment-1",
            "user": {"id": "reviewer-1"},
            "createdAt": "2026-12-16T11:05:00Z",
            "updatedAt": "2026-12-16T11:05:00Z"
        }));
    }
    json!({
        "data": {
            "issues": conn(json!([{
                "id": "linear-uuid-42",
                "identifier": "ACME-42",
                "title": "Ship Bitbucket and Linear dispatch",
                "state": {"type": "unstarted"},
                "createdAt": "2026-12-15T14:00:00Z",
                "updatedAt": "2026-12-16T11:00:00Z",
                "priority": 2,
                "description": "Implement direct workflow dispatch for ACME-42",
                "creator": {"id": "linear-user-1"},
                "assignee": {"id": "linear-user-1"},
                "labels": conn(json!([])),
                "comments": conn(json!(comments))
            }]))
        }
    })
    .to_string()
}

pub(super) fn linear_snapshot(
    comment_count: usize,
    now: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(parse_linear_response(
        &linear_response_body_with_comments(comment_count),
        now,
    )?)
}

pub(super) fn linear_error_result(
    now: Timestamp,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: now,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors,
    })?)
}
