mod commands;
mod direct_fix;
mod intervention_and_metadata;

use std::{num::NonZeroU32, path::PathBuf};

use agent_supervisor_collect::{
    bitbucket::{BitbucketConfig, digest_bitbucket},
    linear::parse_response as parse_linear_response,
};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, CiConclusion, CommitSha, EventId, Forge, NonEmptyText,
    PullRequestKey, PullRequestNumber, RepositoryId, Timestamp,
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{RunPolicies, dispatch::WorkflowDispatcher},
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, RunMode, StateStore,
};
use serde_json::json;

use super::*;
use crate::dispatch::dispatch_support::harness::dispatcher_with;
use commands::StepLog406Commands;

const SECOND_STEP_UUID: &str = "{bbbbbbbb-cccc-dddd-eeee-ffffffffffff}";
const SECOND_HEAD_SHA: &str = "b2c3d4e5f60123456789abcdef0123456789abcd";
const SECRET_TOKEN: &str = "bb-secret-bearer-token-999";
const SECRET_LOG_BODY: &str = "RAW_STEP_LOG_PRIVATE_KEY=hunter2";

type StepLogEnv = (
    PathBuf,
    StateStore,
    WorkflowDispatcher<StepLog406Commands>,
    RunPolicies,
);

fn setup_step_log_env(
    label: &str,
    commands: StepLog406Commands,
) -> Result<StepLogEnv, Box<dyn Error>> {
    let root = temp_dir(label)?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = dispatcher_with(sources.dispatch.clone().ok_or("dispatch config")?, commands);
    let policies = multi_start_policies(sources.planning);
    Ok((root, store, dispatcher, policies))
}

fn bitbucket_step_snapshot(
    head_sha: &str,
    step_uuid: &str,
    step_state: &str,
    completed_on: &str,
    now: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let mut responses = bitbucket_responses_json(step_state, "SUCCESSFUL", 1);
    let map = responses.as_object_mut().ok_or("responses object")?;
    map.insert(
        format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50"),
        json!({
            "values": [{
                "id": 42,
                "title": "Fix billing pipeline",
                "state": "OPEN",
                "draft": false,
                "updated_on": completed_on,
                "author": {"uuid": "{work-bot}"},
                "source": {"commit": {"hash": head_sha}},
                "links": {"html": {"href": format!("https://bitbucket.org/{REPO}/pull-requests/42")}}
            }]
        }),
    );
    let pipeline_state = if step_state == "FAILED" {
        json!({"name": "IN_PROGRESS"})
    } else {
        json!({"name": "COMPLETED", "result": {"name": step_state}})
    };
    map.insert(
        format!("/repositories/{REPO}/pipelines?target.commit.hash={head_sha}&pagelen=100"),
        json!({
            "values": [{
                "uuid": PIPELINE_UUID,
                "build_number": 9,
                "target": {"commit": {"hash": head_sha}},
                "state": pipeline_state,
                "created_on": completed_on,
                "completed_on": completed_on
            }]
        }),
    );
    map.insert(
        format!(
            "/repositories/{REPO}/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps?pagelen=100"
        ),
        json!({
            "values": [{
                "uuid": step_uuid,
                "name": "Cargo check",
                "run_number": 1,
                "state": {"name": "COMPLETED", "result": {"name": step_state}},
                "started_on": completed_on,
                "completed_on": completed_on
            }]
        }),
    );
    map.insert(
        format!("/repositories/{REPO}/commit/{head_sha}/statuses?pagelen=100"),
        json!({"values": []}),
    );
    map.insert(
        format!("/repositories/{REPO}/commit/{head_sha}/comments?pagelen=100"),
        json!({"values": []}),
    );
    let config = BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?;
    Ok(digest_bitbucket(
        &config,
        None,
        now,
        &StubBktTransport(responses),
    )?)
}

fn multi_start_policies(mut planning: PlanPolicy) -> RunPolicies {
    planning.caps.active_per_repo = 2;
    planning.caps.new_starts_per_pass = 2;
    for rule in planning.repositories.values_mut() {
        rule.active_cap = Some(2);
    }
    RunPolicies {
        planning,
        ..RunPolicies::default()
    }
}

fn assert_sanitized_diagnostic(text: &str) {
    assert!(
        text.contains("view_failed_check_logs") && text.contains("HTTP 406"),
        "expected operation and HTTP 406 in diagnostic: {text}"
    );
    for forbidden in [
        SECRET_TOKEN,
        SECRET_LOG_BODY,
        "Authorization",
        "Bearer",
        "Accept:",
        "application/json",
    ] {
        assert!(
            !text.contains(forbidden),
            "diagnostic leaked forbidden fragment `{forbidden}`: {text}"
        );
    }
}

fn build_step_intervention(
    adapter: &AdapterResult,
    id: &str,
    head_sha: &str,
    summary: &str,
    at: &str,
) -> Result<DecisionRecord, Box<dyn Error>> {
    let pr_key = PullRequestKey::new(
        Forge::Bitbucket,
        RepositoryId::parse(REPO)?,
        PullRequestNumber::new(42)?,
    );
    let ci_id = adapter
        .pull_requests()
        .first()
        .and_then(|pr| {
            pr.ci_runs()
                .iter()
                .find(|run| run.id().as_str().starts_with("step/"))
        })
        .ok_or("expected bitbucket step ci run")?
        .id()
        .clone();
    Ok(DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("ci_intervention")?,
        vec![
            EventId::CiRun {
                pr: pr_key.clone(),
                ci_id,
                attempt: NonZeroU32::new(1).ok_or("nonzero")?,
                conclusion: CiConclusion::Failure,
            },
            EventId::PullRequestHead {
                pr: pr_key,
                head_sha: CommitSha::parse(head_sha)?,
            },
        ],
        NonEmptyText::parse(summary)?,
        ts(at)?,
    )?)
}

fn bb_step_adapter(
    head_sha: &str,
    step_uuid: &str,
    step_state: &str,
    completed_on: &str,
    at: &str,
) -> Result<StaticAdapter, Box<dyn Error>> {
    Ok(StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_step_snapshot(head_sha, step_uuid, step_state, completed_on, ts(at)?)?,
    })
}

fn empty_linear_adapter(at: &str) -> Result<StaticAdapter, Box<dyn Error>> {
    Ok(StaticAdapter {
        id: AdapterId::Linear,
        result: parse_linear_response(
            &json!({"data":{"issues":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}).to_string(),
            ts(at)?,
        )?,
    })
}

fn run_step_pass(
    store: &StateStore,
    at: &str,
    dispatcher: &WorkflowDispatcher<StepLog406Commands>,
    adapters: &[&dyn AdapterSource],
    policies: &RunPolicies,
) -> Result<agent_supervisor_runtime::run::RunReport, Box<dyn Error>> {
    Ok(run_pass_with_planning(
        store,
        ts(at)?,
        &dispatcher.commands,
        adapters,
        &Quota,
        dispatcher,
        policies,
    )?)
}

fn insert_pending_step_intervention(
    store: &StateStore,
    adapter: &AdapterResult,
    id: &str,
    head_sha: &str,
    summary: &str,
    at: &str,
) -> TestResult {
    let intervention = build_step_intervention(adapter, id, head_sha, summary, at)?;
    let lock = acquire_lock(store)?;
    let mut state = lock.load_state()?.ok_or("state")?;
    state.insert_pending_decision(intervention)?;
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}
