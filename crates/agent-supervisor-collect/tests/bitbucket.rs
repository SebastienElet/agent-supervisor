use std::{
    cell::RefCell,
    error::Error,
    fs,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use agent_supervisor_collect::bitbucket::{
    BitbucketConfig, BitbucketEdition, BitbucketError, BktCliTransport, BktTransport,
    digest_bitbucket,
};
use agent_supervisor_collect::github::{DigestSnapshot, reconcile_snapshot};
use agent_supervisor_domain::{
    AdapterResult, CiConclusion, CiStatus, ConsumptionUnit, EventId, PartialErrorScope,
    RepositoryId, TaskState, Timestamp,
};

const PRS: &str = "/repositories/acme/service/pullrequests?state=OPEN&pagelen=50";
const STATUSES: &str = "/repositories/acme/service/commit/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/statuses?pagelen=100";
const COMMENTS: &str = "/repositories/acme/service/pullrequests/42/comments?pagelen=100";
const TASKS: &str = "/repositories/acme/service/pullrequests/42/tasks?pagelen=100";
const PIPELINES: &str = "/repositories/acme/service/pipelines?target.commit.hash=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&pagelen=100";
const STEPS: &str = "/repositories/acme/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps?pagelen=100";

struct FixtureTransport {
    responses: serde_json::Value,
    calls: RefCell<Vec<String>>,
}

impl FixtureTransport {
    fn response_mut(&mut self, path: &str) -> Result<&mut serde_json::Value, Box<dyn Error>> {
        self.responses
            .get_mut(path)
            .ok_or_else(|| format!("missing fixture response: {path}").into())
    }

    fn first_mut(&mut self, path: &str) -> Result<&mut serde_json::Value, Box<dyn Error>> {
        self.response_mut(path)?
            .pointer_mut("/values/0")
            .ok_or_else(|| "missing first fixture value".into())
    }

    fn cloud() -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            responses: serde_json::from_str(include_str!(
                "../../../tests/fixtures/bitbucket_cloud.json"
            ))?,
            calls: RefCell::new(Vec::new()),
        })
    }
}

impl BktTransport for FixtureTransport {
    fn get(&self, path: &str) -> Result<String, BitbucketError> {
        self.calls.borrow_mut().push(path.to_owned());
        self.responses
            .get(path)
            .map(ToString::to_string)
            .ok_or_else(|| BitbucketError::Transport(format!("unexpected path: {path}")))
    }
}

fn config() -> Result<BitbucketConfig, Box<dyn Error>> {
    Ok(BitbucketConfig::new(
        vec![RepositoryId::parse("acme/service")?],
        BitbucketEdition::Cloud,
    )?)
}

fn collect(transport: &FixtureTransport) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(digest_bitbucket(
        &config()?,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        transport,
    )?)
}

fn snapshot(result: &AdapterResult) -> DigestSnapshot {
    DigestSnapshot {
        pull_requests: result.pull_requests().to_vec(),
        tickets: Vec::new(),
        api_consumption: Some(result.api_consumption().clone()),
    }
}

fn events(result: &AdapterResult) -> Vec<String> {
    result.event_ids().iter().map(ToString::to_string).collect()
}

#[path = "bitbucket/collection.rs"]
mod collection;

#[path = "bitbucket/commit_sha.rs"]
mod commit_sha;

#[path = "bitbucket/pagination.rs"]
mod pagination;

#[path = "bitbucket/budget.rs"]
mod budget;

#[test]
fn data_center_uses_native_endpoints_without_cloud_pipelines() -> Result<(), Box<dyn Error>> {
    let transport = FixtureTransport {
        responses: serde_json::from_str(include_str!(
            "../../../tests/fixtures/bitbucket_data_center.json"
        ))?,
        calls: RefCell::new(Vec::new()),
    };
    let config = BitbucketConfig::new(
        vec![RepositoryId::parse("ACME/service")?],
        BitbucketEdition::DataCenter,
    )?
    .with_polling(120, 5000, 100)?;
    let result = digest_bitbucket(
        &config,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    assert_eq!(result.api_consumption().consumed(), 4);
    assert_eq!(
        result
            .api_consumption()
            .limit()
            .map(std::num::NonZeroU64::get),
        Some(5000)
    );
    assert!(
        !transport
            .calls
            .borrow()
            .iter()
            .any(|path| path.contains("pipelines"))
    );
    let pr = result.pull_requests().first().ok_or("missing DC PR")?;
    assert_eq!(pr.updated_at().as_str(), "2026-12-16T11:00:00.123Z");
    assert_eq!(
        pr.tasks()
            .first()
            .map(agent_supervisor_domain::PullRequestTask::state),
        Some(TaskState::Open)
    );
    assert!(
        events(&result).contains(&"bitbucket:ACME/service#42:comment=9007199254740994".to_owned())
    );
    assert!(
        events(&result)
            .contains(&"bitbucket:ACME/service#42:task=9223372036854775807:open".to_owned())
    );
    assert!(events(&result).contains(&"bitbucket:ACME/service#42:ci=status/tests%3Aunit/SUCCESSFUL/2026-12-16T11%3A01%3A00.123Z:attempt=1:success".to_owned()));
    assert_eq!(
        pr.ci_runs()
            .first()
            .and_then(agent_supervisor_domain::CiRun::conclusion),
        Some(CiConclusion::Success)
    );
    Ok(())
}

#[test]
fn one_failed_pr_does_not_discard_healthy_prs() -> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let mut invalid = transport.first_mut(PRS)?.clone();
    *invalid.get_mut("id").ok_or("id")? = 43.into();
    *invalid.pointer_mut("/source/commit/hash").ok_or("hash")? = serde_json::Value::Null;
    transport
        .response_mut(PRS)?
        .get_mut("values")
        .ok_or("values")?
        .as_array_mut()
        .ok_or("PRs")?
        .push(invalid);
    let result = collect(&transport)?;
    assert_eq!(result.pull_requests().len(), 1);
    assert_eq!(result.partial_errors().len(), 1);
    assert!(
        matches!(result.partial_errors().first().map(agent_supervisor_domain::PartialError::scope), Some(PartialErrorScope::PullRequest {number,..}) if number.get() == 43)
    );
    assert_eq!(result.api_consumption().consumed(), 6);
    Ok(())
}

#[test]
fn missing_transport_responses_are_partial_and_counted() -> Result<(), Box<dyn Error>> {
    for path in [PRS, STATUSES, COMMENTS, TASKS, PIPELINES, STEPS] {
        let mut transport = FixtureTransport::cloud()?;
        transport
            .responses
            .as_object_mut()
            .ok_or("responses")?
            .remove(path);
        let result = collect(&transport)?;
        assert!(result.is_partial());
        assert!(result.event_ids().is_empty());
        assert_eq!(
            result.api_consumption().consumed(),
            u64::try_from(transport.calls.borrow().len())?
        );
    }
    Ok(())
}

#[test]
fn data_center_requires_terminal_page_metadata() -> Result<(), Box<dyn Error>> {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/bitbucket_data_center.json"
    ))?;
    let config = BitbucketConfig::new(
        vec![RepositoryId::parse("ACME/service")?],
        BitbucketEdition::DataCenter,
    )?;
    for path in fixture.as_object().ok_or("responses")?.keys() {
        for last_page in [serde_json::Value::Null, false.into()] {
            let mut responses = fixture.clone();
            *responses
                .get_mut(path)
                .and_then(|page| page.get_mut("isLastPage"))
                .ok_or("isLastPage")? = last_page;
            let transport = FixtureTransport {
                responses,
                calls: RefCell::new(Vec::new()),
            };
            let result = digest_bitbucket(
                &config,
                None,
                Timestamp::parse("2026-12-16T12:00:00Z")?,
                &transport,
            )?;
            assert!(result.is_partial());
            assert!(result.event_ids().is_empty());
        }
    }
    Ok(())
}

#[test]
fn skipped_poll_retains_existing_partial_scopes() -> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    *transport
        .first_mut(STATUSES)?
        .get_mut("state")
        .ok_or("missing field")? = "UNKNOWN".into();
    let previous = collect(&transport)?;
    let skipped = digest_bitbucket(
        &config()?,
        Some(&previous),
        Timestamp::parse("2026-12-16T12:02:00Z")?,
        &transport,
    )?;
    assert!(
        previous
            .partial_errors()
            .iter()
            .all(|error| skipped.partial_errors().contains(error))
    );
    Ok(())
}

#[test]
fn unnamed_steps_remain_observable() -> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    transport
        .first_mut(STEPS)?
        .as_object_mut()
        .ok_or("step")?
        .remove("name");
    let result = collect(&transport)?;
    assert!(!result.is_partial());
    assert!(result.event_ids().iter().any(
        |event| matches!(event, EventId::CiRun {ci_id,..} if ci_id.as_str().starts_with("step/"))
    ));
    Ok(())
}

#[test]
fn inconsistent_pipeline_states_and_execution_times_are_partial() -> Result<(), Box<dyn Error>> {
    for (path, field, invalid) in [
        (
            PIPELINES,
            "state",
            serde_json::json!({"name":"COMPLETED","result":{"name":"IN_PROGRESS"}}),
        ),
        (
            STEPS,
            "state",
            serde_json::json!({"name":"COMPLETED","result":{"name":"PENDING"}}),
        ),
        (PIPELINES, "completed_on", "2026-12-16T10:00:00Z".into()),
        (STEPS, "completed_on", "2026-12-16T10:00:00Z".into()),
    ] {
        let mut transport = FixtureTransport::cloud()?;
        *transport.first_mut(path)?.get_mut(field).ok_or("field")? = invalid;
        let result = collect(&transport)?;
        assert!(result.is_partial(), "{path} {field}");
        assert!(result.event_ids().is_empty());
    }
    Ok(())
}

#[path = "../../../tests/support/mod.rs"]
mod support;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, Box<dyn Error>> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-bitbucket-{}-{nonce}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn script(&self, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.0.join("bkt");
        support::write_executable(&path, &format!("#!/bin/sh\n{body}\n"))?;
        Ok(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn bkt_transport_preserves_raw_ids_and_rejects_failed_or_invalid_output()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    let binary = tmp.script("printf '%s' '{\"id\":9223372036854775807}'")?;
    let transport = BktCliTransport::with_binary(binary, Duration::from_secs(2), None);
    assert_eq!(transport.get("/test")?, "{\"id\":9223372036854775807}");
    tmp.script("printf '%s' '{\"values\":[]}'\nprintf '%s' 'synthetic-secret' >&2\nexit 1")?;
    let error = transport
        .get("/test")
        .err()
        .ok_or("expected command failure")?;
    assert!(!error.to_string().contains("synthetic-secret"));
    assert!(matches!(error, BitbucketError::Transport(_)));
    tmp.script("printf '\\377'")?;
    assert!(transport.get("/test").is_err());
    tmp.script("printf '{broken'")?;
    let result = digest_bitbucket(
        &config()?,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert!(result.is_partial());
    assert!(result.event_ids().is_empty());
    let missing = BktCliTransport::with_binary(tmp.0.join("missing"), Duration::from_secs(1), None);
    assert!(missing.get("/test").is_err());
    Ok(())
}

#[test]
fn bkt_timeout_kills_and_reaps_direct_child() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    let binary = tmp.script("exec sleep 10")?;
    let transport = BktCliTransport::with_binary(binary, Duration::from_millis(100), None);
    let started = Instant::now();
    assert!(transport.get("/test").is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
    Ok(())
}
