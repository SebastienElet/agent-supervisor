use std::{
    cell::RefCell,
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use agent_supervisor::{
    bitbucket::{
        BitbucketConfig, BitbucketEdition, BitbucketError, BktCliTransport, BktTransport,
        digest_bitbucket,
    },
    digest::{DigestSnapshot, reconcile_snapshot},
    state::{
        AdapterResult, CiConclusion, CiStatus, ConsumptionUnit, EventId, PartialErrorScope,
        RepositoryId, TaskState, Timestamp,
    },
};

const PRS: &str = "/repositories/acme/service/pullrequests?state=OPEN&pagelen=100";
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
            responses: serde_json::from_str(include_str!("fixtures/bitbucket_cloud.json"))?,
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

#[test]
fn cloud_comments_and_tasks_preserve_integer_ids_above_javascript_precision()
-> Result<(), Box<dyn Error>> {
    let result = digest_bitbucket(
        &config()?,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &FixtureTransport::cloud()?,
    )?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    let events: Vec<String> = result.event_ids().iter().map(ToString::to_string).collect();
    assert!(events.contains(&"bitbucket:acme/service#42:comment=9007199254740993".to_owned()));
    assert!(events.contains(&"bitbucket:acme/service#42:task=9223372036854775807:open".to_owned()));
    assert!(events.contains(&"bitbucket:acme/service#42:comment=9007199254740994".to_owned()));
    let serialized = serde_json::to_string(&result)?;
    let roundtrip: AdapterResult = serde_json::from_str(&serialized)?;
    assert_eq!(roundtrip, result);
    for event in result.event_ids() {
        assert_eq!(event.to_string().parse::<EventId>()?, event);
    }
    Ok(())
}

#[test]
fn cloud_pipelines_keep_uuid_build_number_and_request_cost() -> Result<(), Box<dyn Error>> {
    let transport = FixtureTransport::cloud()?;
    let result = collect(&transport)?;
    assert!(!result.is_partial());
    assert_eq!(result.api_consumption().unit(), ConsumptionUnit::Requests);
    assert_eq!(result.api_consumption().consumed(), 6);
    assert_eq!(result.api_consumption().remaining(), None);
    assert_eq!(
        result
            .api_consumption()
            .limit()
            .map(std::num::NonZeroU64::get),
        Some(1000)
    );
    let pr = result.pull_requests().first().ok_or("missing PR")?;
    assert_eq!(pr.updated_at().as_str(), "2026-12-16T11:00:00.123456Z");
    assert!(
        pr.ci_runs()
            .iter()
            .any(|run| run.name().as_str() == "Pipeline #4294967297")
    );
    assert!(events(&result).contains(&"bitbucket:acme/service#42:ci=pipeline/%7B11111111-2222-3333-4444-555555555555%7D/2026-12-16T11%3A01%3A00Z:attempt=1:success".to_owned()));
    assert_eq!(
        *transport.calls.borrow(),
        [PRS, STATUSES, COMMENTS, TASKS, PIPELINES, STEPS]
    );
    assert!(
        reconcile_snapshot(&snapshot(&result), &result)
            .new_events
            .is_empty()
    );
    Ok(())
}

#[test]
fn commit_status_identity_tracks_key_state_and_updated_on() -> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let before = collect(&transport)?;
    assert!(events(&before).contains(&"bitbucket:acme/service#42:ci=status/tests%3Aunit/SUCCESSFUL/2026-12-16T11%3A01%3A00Z:attempt=1:success".to_owned()));
    *transport
        .first_mut(STATUSES)?
        .get_mut("updated_on")
        .ok_or("missing field")? = "2026-12-16T11:02:00+00:00".into();
    let after = collect(&transport)?;
    let new_events = reconcile_snapshot(&snapshot(&before), &after).new_events;
    assert_eq!(new_events.len(), 1);
    assert_eq!(new_events.first().map(ToString::to_string), Some("bitbucket:acme/service#42:ci=status/tests%3Aunit/SUCCESSFUL/2026-12-16T11%3A02%3A00Z:attempt=1:success".to_owned()));
    *transport
        .first_mut(STATUSES)?
        .get_mut("state")
        .ok_or("missing field")? = "FAILED".into();
    let failed = collect(&transport)?;
    assert!(
        events(&failed)
            .iter()
            .any(|event| event.ends_with("/FAILED/2026-12-16T11%3A02%3A00Z:attempt=1:failure"))
    );
    *transport
        .first_mut(STATUSES)?
        .get_mut("key")
        .ok_or("missing field")? = "other".into();
    assert!(
        events(&collect(&transport)?)
            .iter()
            .any(|event| event.contains("ci=status/other/FAILED/"))
    );
    Ok(())
}

#[test]
fn completed_step_retry_in_same_pipeline_emits_event_even_with_same_conclusion()
-> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let before = collect(&transport)?;
    *transport.response_mut(STEPS)? =
        serde_json::from_str(include_str!("fixtures/bitbucket_step_retry.json"))?;
    let after = collect(&transport)?;
    assert!(!after.is_partial());
    let new_events = reconcile_snapshot(&snapshot(&before), &after).new_events;
    assert_eq!(new_events.len(), 1);
    assert_eq!(new_events.first().map(ToString::to_string), Some("bitbucket:acme/service#42:ci=step/%7B11111111-2222-3333-4444-555555555555%7D/%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D/2026-12-16T11%3A10%3A00Z:attempt=2:success".to_owned()));
    transport
        .first_mut(STEPS)?
        .as_object_mut()
        .ok_or("step object")?
        .remove("run_number");
    let without_counter = collect(&transport)?;
    assert_eq!(
        reconcile_snapshot(&snapshot(&before), &without_counter)
            .new_events
            .len(),
        1
    );
    assert!(
        events(&without_counter)
            .iter()
            .any(|event| event.contains("11%3A10%3A00Z:attempt=1:success"))
    );
    Ok(())
}

#[test]
fn queued_and_running_ci_do_not_emit_completion_events() -> Result<(), Box<dyn Error>> {
    for state in ["PENDING", "IN_PROGRESS"] {
        let mut transport = FixtureTransport::cloud()?;
        *transport
            .first_mut(STATUSES)?
            .get_mut("state")
            .ok_or("missing field")? = state.into();
        *transport
            .first_mut(PIPELINES)?
            .get_mut("state")
            .ok_or("missing field")? = serde_json::json!({"name":state});
        *transport
            .first_mut(STEPS)?
            .get_mut("state")
            .ok_or("missing field")? = serde_json::json!({"name":state});
        let result = collect(&transport)?;
        assert!(!result.is_partial(), "{:?}", result.partial_errors());
        assert!(
            !result
                .event_ids()
                .iter()
                .any(|event| matches!(event, EventId::CiRun { .. }))
        );
        let expected = if state == "PENDING" {
            CiStatus::Queued
        } else {
            CiStatus::InProgress
        };
        assert!(
            result
                .pull_requests()
                .iter()
                .flat_map(agent_supervisor::state::PullRequest::ci_runs)
                .all(|run| run.status() == expected && run.conclusion().is_none())
        );
    }
    Ok(())
}

#[test]
fn task_resolution_changes_event_but_comment_edits_do_not() -> Result<(), Box<dyn Error>> {
    let mut transport = FixtureTransport::cloud()?;
    let before = collect(&transport)?;
    *transport
        .first_mut(TASKS)?
        .get_mut("state")
        .ok_or("missing field")? = "RESOLVED".into();
    *transport
        .first_mut(COMMENTS)?
        .get_mut("updated_on")
        .ok_or("missing field")? = "2026-12-16T11:59:00Z".into();
    let result = collect(&transport)?;
    let new_events = reconcile_snapshot(&snapshot(&before), &result).new_events;
    assert_eq!(new_events.len(), 1);
    assert_eq!(
        new_events.first().map(ToString::to_string),
        Some("bitbucket:acme/service#42:task=9223372036854775807:resolved".to_owned())
    );
    Ok(())
}

#[test]
fn invalid_nested_facts_suppress_entire_pr_and_preserve_previous_snapshot()
-> Result<(), Box<dyn Error>> {
    let good = collect(&FixtureTransport::cloud()?)?;
    for (path, field, invalid) in [
        (STATUSES, "state", serde_json::json!("FUTURE_STATE")),
        (STATUSES, "key", serde_json::json!(null)),
        (STATUSES, "updated_on", serde_json::json!("not a date")),
        (
            COMMENTS,
            "id",
            serde_json::json!(9_223_372_036_854_775_808_u64.to_string()),
        ),
        (COMMENTS, "id", serde_json::json!(9_007_199_254_740_992.0)),
        (COMMENTS, "id", serde_json::json!(-1)),
        (COMMENTS, "user", serde_json::json!(null)),
        (
            COMMENTS,
            "updated_on",
            serde_json::json!("2020-01-01T00:00:00Z"),
        ),
        (COMMENTS, "deleted", serde_json::json!(null)),
        (TASKS, "id", serde_json::json!(0)),
        (TASKS, "state", serde_json::json!("unknown")),
        (TASKS, "content", serde_json::json!(null)),
        (STEPS, "run_number", serde_json::json!(4_294_967_296_u64)),
        (STEPS, "run_number", serde_json::json!(0)),
        (STEPS, "started_on", serde_json::json!(null)),
        (STEPS, "completed_on", serde_json::json!(null)),
        (PIPELINES, "uuid", serde_json::json!(null)),
        (PIPELINES, "build_number", serde_json::json!(0)),
        (
            PIPELINES,
            "target",
            serde_json::json!({"commit":{"hash":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}),
        ),
    ] {
        let mut transport = FixtureTransport::cloud()?;
        *transport
            .first_mut(path)?
            .get_mut(field)
            .ok_or("missing field")? = invalid;
        let result = collect(&transport)?;
        assert!(result.pull_requests().is_empty(), "{path} {field}");
        assert!(result.event_ids().is_empty());
        assert!(matches!(
            result
                .partial_errors()
                .first()
                .map(agent_supervisor::state::PartialError::scope),
            Some(PartialErrorScope::PullRequest { .. })
        ));
        let reconciled = reconcile_snapshot(&snapshot(&good), &result);
        assert!(reconciled.new_events.is_empty());
        assert_eq!(reconciled.snapshot.pull_requests, good.pull_requests());
    }
    Ok(())
}

#[test]
fn duplicate_identifiers_are_rejected_at_their_scope() -> Result<(), Box<dyn Error>> {
    for path in [PRS, STATUSES, COMMENTS, TASKS, STEPS, PIPELINES] {
        let mut transport = FixtureTransport::cloud()?;
        let duplicate = transport.first_mut(path)?.clone();
        transport
            .response_mut(path)?
            .get_mut("values")
            .ok_or("values")?
            .as_array_mut()
            .ok_or("values")?
            .push(duplicate);
        let result = collect(&transport)?;
        assert!(result.is_partial(), "{path}");
        assert!(result.event_ids().is_empty(), "{path}");
    }
    Ok(())
}

#[test]
fn incomplete_pages_are_not_mistaken_for_empty_or_complete_facts() -> Result<(), Box<dyn Error>> {
    for path in [PRS, STATUSES, COMMENTS, TASKS, PIPELINES, STEPS] {
        let mut transport = FixtureTransport::cloud()?;
        transport
            .response_mut(path)?
            .as_object_mut()
            .ok_or("page")?
            .insert("next".to_owned(), "https://untrusted.invalid/next".into());
        let result = collect(&transport)?;
        assert!(result.is_partial(), "{path}");
        assert!(result.event_ids().is_empty());
        assert!(
            !transport
                .calls
                .borrow()
                .iter()
                .any(|path| path.contains("untrusted"))
        );
    }
    let mut transport = FixtureTransport::cloud()?;
    *transport.response_mut(PRS)? = serde_json::json!({"values":[]});
    let result = collect(&transport)?;
    assert!(!result.is_partial());
    assert!(result.pull_requests().is_empty());
    assert_eq!(result.api_consumption().consumed(), 1);
    for invalid in [
        serde_json::json!(null),
        serde_json::json!({}),
        serde_json::json!({"error":{"message":"denied"}}),
        serde_json::json!({"values":null}),
    ] {
        *transport.response_mut(PRS)? = invalid;
        let result = collect(&transport)?;
        assert!(result.is_partial());
        assert!(matches!(
            result
                .partial_errors()
                .first()
                .map(agent_supervisor::state::PartialError::scope),
            Some(PartialErrorScope::Repository { .. })
        ));
    }
    Ok(())
}

#[test]
fn polling_skips_without_sliding_last_success_time_or_duplicating_events()
-> Result<(), Box<dyn Error>> {
    let transport = FixtureTransport::cloud()?;
    let mut previous = collect(&transport)?;
    transport.calls.borrow_mut().clear();
    for time in [
        "2026-12-16T12:02:00Z",
        "2026-12-16T12:04:00Z",
        "2026-12-16T12:09:59.999999999Z",
    ] {
        let result = digest_bitbucket(
            &config()?,
            Some(&previous),
            Timestamp::parse(time)?,
            &transport,
        )?;
        assert_eq!(result.api_consumption().consumed(), 0);
        assert!(transport.calls.borrow().is_empty());
        assert_eq!(result.collected_at().as_str(), "2026-12-16T12:00:00Z");
        assert_eq!(result.pull_requests(), previous.pull_requests());
        assert!(
            reconcile_snapshot(&snapshot(&previous), &result)
                .new_events
                .is_empty()
        );
        let fresh_consumer = reconcile_snapshot(&DigestSnapshot::empty(), &result);
        assert!(fresh_consumer.skipped);
        assert!(fresh_consumer.new_events.is_empty());
        previous = result;
    }
    let result = digest_bitbucket(
        &config()?,
        Some(&previous),
        Timestamp::parse("2026-12-16T12:10:00Z")?,
        &transport,
    )?;
    assert!(!result.is_partial());
    assert_eq!(result.api_consumption().consumed(), 6);
    assert_eq!(result.collected_at().as_str(), "2026-12-16T12:10:00Z");
    Ok(())
}

#[test]
fn polling_budget_is_configurable_and_enforced_before_extra_requests() -> Result<(), Box<dyn Error>>
{
    assert_eq!(config()?.poll_interval_secs(), 600);
    for (interval, hourly, budget) in [
        (0, 1000, 1),
        (600, 0, 1),
        (600, 1000, 0),
        (120, 1000, 34),
        (600, 1001, 100),
    ] {
        assert!(config()?.with_polling(interval, hourly, budget).is_err());
    }
    let config = config()?.with_polling(120, 1000, 5)?;
    let transport = FixtureTransport::cloud()?;
    let result = digest_bitbucket(
        &config,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert_eq!(result.api_consumption().consumed(), 5);
    assert_eq!(transport.calls.borrow().len(), 5);
    assert!(result.is_partial());
    assert!(result.event_ids().is_empty());
    assert!(BitbucketConfig::new(vec![], BitbucketEdition::Cloud).is_err());
    assert!(
        BitbucketConfig::new(
            vec![RepositoryId::parse("acme/group/service")?],
            BitbucketEdition::Cloud
        )
        .is_err()
    );
    assert!(
        BitbucketConfig::new(
            vec![
                RepositoryId::parse("acme/service")?,
                RepositoryId::parse("ACME/service")?
            ],
            BitbucketEdition::Cloud
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn data_center_uses_native_endpoints_without_cloud_pipelines() -> Result<(), Box<dyn Error>> {
    let transport = FixtureTransport {
        responses: serde_json::from_str(include_str!("fixtures/bitbucket_data_center.json"))?,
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
            .map(agent_supervisor::state::PullRequestTask::state),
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
            .and_then(agent_supervisor::state::CiRun::conclusion),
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
        matches!(result.partial_errors().first().map(agent_supervisor::state::PartialError::scope), Some(PartialErrorScope::PullRequest {number,..}) if number.get() == 43)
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
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/bitbucket_data_center.json"))?;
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

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, Box<dyn Error>> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-bitbucket-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn script(&self, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.0.join("bkt");
        fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture_script(tmp: &TempDir) -> Result<PathBuf, Box<dyn Error>> {
    let transport = FixtureTransport::cloud()?;
    let mut cases = Vec::new();
    for (index, (path, response)) in transport
        .responses
        .as_object()
        .ok_or("responses")?
        .iter()
        .enumerate()
    {
        fs::write(tmp.0.join(format!("{index}.json")), response.to_string())?;
        cases.push(format!(
            "'{path}') cat \"$BITBUCKET_FIXTURES/{index}.json\" ;;"
        ));
    }
    tmp.script(&format!("printf '%s\\n' \"$*\" >> \"$BITBUCKET_FIXTURES/args.log\"\ncase \"$2\" in\n{}\n*) exit 7 ;;\nesac", cases.join("\n")))
}

fn cli(tmp: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"));
    command
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", tmp.0.display()))
        .env("BITBUCKET_FIXTURES", &tmp.0);
    command.args(["digest", "--forge", "bitbucket", "--repo", "acme/service"]);
    command
}

#[test]
fn cli_uses_bkt_context_and_emits_normalized_json_and_summary() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    fixture_script(&tmp)?;
    let output = cli(&tmp)
        .args(["--json", "--bkt-context", "work"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let result: AdapterResult = serde_json::from_slice(&output.stdout)?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    assert!(
        events(&result).contains(&"bitbucket:acme/service#42:comment=9007199254740993".to_owned())
    );
    assert_eq!(
        fs::read_to_string(tmp.0.join("args.log"))?
            .lines()
            .collect::<Vec<_>>(),
        [PRS, STATUSES, COMMENTS, TASKS, PIPELINES, STEPS]
            .map(|path| format!("api {path} --method GET --context work"))
    );
    let output = cli(&tmp).output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains(
        "bitbucket digest [ok]: 1 PR(s), 0 partial error(s), requests=6, poll interval=600s"
    ));
    let previous_path = tmp.0.join("previous.json");
    fs::write(&previous_path, serde_json::to_string(&result)?)?;
    let output = cli(&tmp)
        .arg("--json")
        .arg("--previous-state")
        .arg(&previous_path)
        .output()?;
    assert!(output.status.success());
    let skipped: AdapterResult = serde_json::from_slice(&output.stdout)?;
    assert_eq!(skipped.api_consumption().consumed(), 0);
    assert_eq!(
        fs::read_to_string(tmp.0.join("args.log"))?.lines().count(),
        12
    );
    assert_eq!(skipped.pull_requests(), result.pull_requests());
    Ok(())
}

#[test]
fn invalid_cli_configuration_never_calls_bkt() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    fixture_script(&tmp)?;
    for args in [
        vec!["--poll-interval-secs", "0"],
        vec!["--poll-interval-secs", "120"],
        vec!["--timeout-secs", "0"],
        vec!["--requests-per-hour", "1001"],
        vec!["--bitbucket-edition", "unknown"],
    ] {
        let output = cli(&tmp).args(args).output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
        assert!(!tmp.0.join("args.log").exists());
    }
    Ok(())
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
