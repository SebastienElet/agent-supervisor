use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_collect::linear::{
    LinearConfig, LinearError, LinearRequest, LinearResponse, LinearTransport, digest_linear,
};
use agent_supervisor_domain::Timestamp;

const COMPLETE: &str = include_str!("../../../../tests/fixtures/linear/complete.json");

struct RecordingTransport {
    calls: RefCell<Vec<LinearRequest>>,
    response: LinearResponse,
}

impl RecordingTransport {
    fn complete() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            response: LinearResponse {
                status_code: 200,
                body: COMPLETE.to_owned(),
                headers: BTreeMap::from([
                    ("X-Complexity".to_owned(), "850".to_owned()),
                    ("X-RateLimit-Requests-Limit".to_owned(), "2500".to_owned()),
                    (
                        "X-RateLimit-Requests-Remaining".to_owned(),
                        "2499".to_owned(),
                    ),
                    (
                        "X-RateLimit-Complexity-Limit".to_owned(),
                        "3000000".to_owned(),
                    ),
                    (
                        "X-RateLimit-Complexity-Remaining".to_owned(),
                        "2999150".to_owned(),
                    ),
                ]),
            },
        }
    }
}

impl LinearTransport for RecordingTransport {
    fn execute(&self, request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        self.calls.borrow_mut().push(request.clone());
        Ok(self.response.clone())
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Result<Self, Box<dyn Error>> {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "linear-polling-test-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn supervisor_deduplicates_comments_and_obsoletes_them_after_dot_transfer()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
    use agent_supervisor_process::route::{
        CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
    };
    use agent_supervisor_runtime::run::{
        DisabledWakeupDispatcher, HerdrSource, KIND_TICKET_COMMENT, LinearAdapterSource, RunStatus,
        run_pass,
    };
    use agent_supervisor_store::store::{RunMode, StateStore};
    struct Herdr;
    impl HerdrSource for Herdr {
        fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
            parse_snapshot_str(include_str!(
                "../../../../tests/fixtures/herdr/snapshot_no_agents.json"
            ))
        }
    }
    struct Codexbar;
    impl CodexbarRunner for Codexbar {
        fn run_usage(&self, _: Provider) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("offline fixture".to_owned()))
        }
        fn run_guard(&self, _: Provider, _: GuardWindow) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("offline fixture".to_owned()))
        }
    }
    struct Sequence(RefCell<std::collections::VecDeque<String>>);
    impl LinearTransport for Sequence {
        fn execute(&self, _: &LinearRequest) -> Result<LinearResponse, LinearError> {
            Ok(LinearResponse {
                status_code: 200,
                headers: BTreeMap::new(),
                body: self.0.borrow_mut().pop_front().unwrap_or_default(),
            })
        }
    }
    let dir = TempDir::new()?;
    let mut changed: serde_json::Value = serde_json::from_str(COMPLETE)?;
    *changed
        .pointer_mut("/data/issues/nodes/0/comments/nodes/0/id")
        .ok_or("comment")? = serde_json::json!("new-comment");
    let mut dot = changed.clone();
    *dot.pointer_mut("/data/issues/nodes/0/labels/nodes/0/name")
        .ok_or("label")? = serde_json::json!("coord:DOT");
    let transport = Sequence(RefCell::new(
        [
            COMPLETE.to_owned(),
            changed.to_string(),
            changed.to_string(),
            dot.to_string(),
        ]
        .into(),
    ));
    let source = LinearAdapterSource::new(LinearConfig::new("ENG".to_owned())?, transport);
    let store = StateStore::new(&dir.0, RunMode::DryRun);
    let mut reports = Vec::new();
    for at in [
        "2026-12-01T10:00:00Z",
        "2026-12-01T10:02:00Z",
        "2026-12-01T10:04:00Z",
        "2026-12-01T10:06:00Z",
    ] {
        reports.push(run_pass(
            &store,
            Timestamp::parse(at)?,
            &Herdr,
            &source,
            &Codexbar,
            &DisabledWakeupDispatcher,
        )?);
    }
    assert_eq!(
        reports.first().ok_or("baseline")?.status,
        RunStatus::BaselineInitialized
    );
    let change = reports.get(1).ok_or("change")?;
    assert_eq!(change.new_events.len(), 1);
    let state = store.load_state()?.ok_or("state")?;
    let id = change.created_decisions.first().ok_or("decision")?;
    assert_eq!(
        state
            .find_decision(id)
            .ok_or("decision record")?
            .kind()
            .as_str(),
        KIND_TICKET_COMMENT
    );
    assert!(reports.get(2).ok_or("replay")?.new_events.is_empty());
    assert_eq!(reports.get(3).ok_or("DOT")?.obsoleted_decisions.len(), 1);
    Ok(())
}

#[test]
fn run_source_enforces_poll_interval_without_sliding_after_skips() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_runtime::run::{AdapterSource, LinearAdapterSource};
    let source = LinearAdapterSource::new(
        LinearConfig::new("ENG".to_owned())?,
        RecordingTransport::complete(),
    );
    let first = source.collect_with_previous(None, Timestamp::parse("2026-12-01T10:00:00Z")?)?;
    let skipped =
        source.collect_with_previous(Some(&first), Timestamp::parse("2026-12-01T10:01:59Z")?)?;
    assert_eq!(skipped.api_consumption().consumed(), 0);
    assert!(skipped.event_ids().is_empty());
    let resumed =
        source.collect_with_previous(Some(&skipped), Timestamp::parse("2026-12-01T10:02:00Z")?)?;
    assert_eq!(resumed.api_consumption().consumed(), 1);
    assert_eq!(resumed.tickets().len(), 1);
    Ok(())
}

#[test]
fn team_query_can_be_narrowed_by_assignee_id() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?
        .with_assignee_id("c3201086-0134-4a90-b2d0-224aff570759".to_owned())?;
    let request = config.request();
    assert_eq!(
        request.variables.pointer("/filter/assignee/id/eq"),
        Some(&serde_json::json!("c3201086-0134-4a90-b2d0-224aff570759"))
    );
    assert!(
        LinearConfig::new("ENG".to_owned())?
            .with_assignee_id(String::new())
            .is_err()
    );
    Ok(())
}

#[test]
fn depleted_quota_is_honored_without_a_cost_or_limit_header() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?;
    for prefix in ["Complexity", "Requests", "Endpoint-Requests"] {
        let mut transport = RecordingTransport::complete();
        transport.response.headers.clear();
        transport
            .response
            .headers
            .insert(format!("X-RateLimit-{prefix}-Remaining"), "0".to_owned());
        transport.response.headers.insert(
            format!("X-RateLimit-{prefix}-Reset"),
            "1796119800000".to_owned(),
        );
        let pass = digest_linear(
            &config,
            None,
            Timestamp::parse("2026-12-01T10:00:00Z")?,
            &transport,
        )?;
        assert!(pass.result.event_ids().is_empty(), "{prefix}");
        assert!(
            agent_supervisor_collect::github::is_rate_limit_skipped(&pass.result),
            "{prefix}"
        );
        assert_eq!(
            pass.result
                .api_consumption()
                .next_poll_at()
                .map(Timestamp::as_str),
            Some("2026-12-01T10:10:00Z")
        );
        assert!(pass.complexity.is_none());
        let _ = digest_linear(
            &config,
            Some(&pass),
            Timestamp::parse("2026-12-01T10:09:59Z")?,
            &transport,
        )?;
        assert_eq!(transport.calls.borrow().len(), 1);
    }
    Ok(())
}

#[test]
fn run_persists_retry_after_across_source_restarts() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::AdapterResult;
    use agent_supervisor_runtime::run::{AdapterSource, LinearAdapterSource};
    let mut transport = RecordingTransport::complete();
    transport.response.status_code = 429;
    transport.response.body =
        include_str!("../../../../tests/fixtures/linear/rate_limited.json").to_owned();
    transport
        .response
        .headers
        .insert("Retry-After".to_owned(), "900".to_owned());
    let source = LinearAdapterSource::new(LinearConfig::new("ENG".to_owned())?, transport);
    let limited = source.collect_with_previous(None, Timestamp::parse("2026-12-01T10:00:00Z")?)?;
    let stored = serde_json::to_value(limited)?;
    assert_eq!(
        stored.pointer("/api_consumption/next_poll_at"),
        Some(&serde_json::json!("2026-12-01T10:15:00Z"))
    );
    let previous: AdapterResult = serde_json::from_value(stored)?;
    let restarted = LinearAdapterSource::new(
        LinearConfig::new("ENG".to_owned())?,
        RecordingTransport::complete(),
    );
    let skipped = restarted
        .collect_with_previous(Some(&previous), Timestamp::parse("2026-12-01T10:02:00Z")?)?;
    assert_eq!(skipped.api_consumption().consumed(), 0);
    let skipped: AdapterResult = serde_json::from_str(&serde_json::to_string(&skipped)?)?;
    let resumed = restarted
        .collect_with_previous(Some(&skipped), Timestamp::parse("2026-12-01T10:15:00Z")?)?;
    assert_eq!(resumed.api_consumption().consumed(), 1);
    Ok(())
}

#[test]
fn run_persists_complexity_and_endpoint_reset_deadlines() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::AdapterResult;
    use agent_supervisor_runtime::run::{AdapterSource, LinearAdapterSource};
    for prefix in ["Complexity", "Endpoint-Requests"] {
        let mut transport = RecordingTransport::complete();
        transport
            .response
            .headers
            .insert(format!("X-RateLimit-{prefix}-Remaining"), "0".to_owned());
        transport.response.headers.insert(
            format!("X-RateLimit-{prefix}-Reset"),
            "1796119800000".to_owned(),
        );
        let source = LinearAdapterSource::new(LinearConfig::new("ENG".to_owned())?, transport);
        let limited =
            source.collect_with_previous(None, Timestamp::parse("2026-12-01T10:00:00Z")?)?;
        let previous: AdapterResult = serde_json::from_str(&serde_json::to_string(&limited)?)?;
        let restarted = LinearAdapterSource::new(
            LinearConfig::new("ENG".to_owned())?,
            RecordingTransport::complete(),
        );
        let skipped = restarted
            .collect_with_previous(Some(&previous), Timestamp::parse("2026-12-01T10:09:59Z")?)?;
        assert_eq!(skipped.api_consumption().consumed(), 0, "{prefix}");
        let resumed = restarted
            .collect_with_previous(Some(&skipped), Timestamp::parse("2026-12-01T10:10:00Z")?)?;
        assert_eq!(resumed.api_consumption().consumed(), 1, "{prefix}");
    }
    Ok(())
}

#[test]
fn polling_metadata_accepts_historical_state_and_rejects_bad_deadlines()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::ApiConsumption;
    let old = serde_json::json!({"unit":"requests", "consumed":1,"remaining":null,"limit":null,"reset_at":null});
    let consumption: ApiConsumption = serde_json::from_value(old.clone())?;
    assert!(consumption.next_poll_at().is_none());
    assert_eq!(serde_json::to_value(consumption)?, old);
    let mut invalid = old;
    invalid
        .as_object_mut()
        .ok_or("object")?
        .insert("next_poll_at".to_owned(), serde_json::json!("tomorrow"));
    assert!(serde_json::from_value::<ApiConsumption>(invalid).is_err());
    Ok(())
}
