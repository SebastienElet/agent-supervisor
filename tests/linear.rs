use std::error::Error;

use agent_supervisor::{
    linear::parse_response,
    state::{AdapterId, Timestamp, Tracker},
};

const COMPLETE: &str = include_str!("fixtures/linear/complete.json");

#[test]
fn normalizes_tickets_and_excludes_dot() -> Result<(), Box<dyn Error>> {
    let result = parse_response(COMPLETE, Timestamp::parse("2026-12-01T10:01:00Z")?)?;
    assert_eq!(result.adapter(), AdapterId::Linear);
    assert_eq!(result.tickets().len(), 1);
    let ticket = result.tickets().first().ok_or("ticket missing")?;
    assert_eq!(ticket.tracker(), Tracker::Linear);
    assert_eq!(ticket.key().as_str(), "ENG-42");
    assert_eq!(ticket.state().as_str(), "in_progress");
    assert_eq!(
        ticket
            .coordinator()
            .map(agent_supervisor::state::CoordinatorId::as_str),
        Some("supervisor")
    );
    assert_eq!(ticket.comments().len(), 1);
    assert_eq!(
        ticket.event_id().to_string(),
        "linear:b6bfed59-57c4-458d-b954-5326e41066f2:state=in_progress:updated=2026-12-01T10:00:00.000Z"
    );
    Ok(())
}

#[test]
fn compares_comments_by_id_even_when_count_and_ticket_timestamp_are_unchanged()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor::digest::{DigestSnapshot, reconcile_snapshot};
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let previous = parse_response(COMPLETE, now.clone())?;
    let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
    *body
        .pointer_mut("/data/issues/nodes/0/comments/nodes/0/id")
        .ok_or("comment id")? = serde_json::json!("new-comment");
    let current = parse_response(&body.to_string(), now)?;
    let snapshot = DigestSnapshot {
        tickets: previous.tickets().to_vec(),
        ..DigestSnapshot::empty()
    };
    let delta = reconcile_snapshot(&snapshot, &current);
    let events: Vec<String> = delta.new_events.iter().map(ToString::to_string).collect();
    assert_eq!(
        events,
        vec!["linear:b6bfed59-57c4-458d-b954-5326e41066f2:comment=new-comment"]
    );
    let replay = reconcile_snapshot(&delta.snapshot, &current);
    assert!(replay.new_events.is_empty());
    Ok(())
}

use agent_supervisor::linear::{
    LinearConfig, LinearError, LinearRequest, LinearResponse, LinearTransport, digest_linear,
};
use std::{cell::RefCell, collections::BTreeMap};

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

#[test]
fn one_filtered_query_records_requests_and_complexity() -> Result<(), Box<dyn Error>> {
    let transport = RecordingTransport::complete();
    let config = LinearConfig::new("ENG".to_owned())?;
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:01:00Z")?,
        &transport,
    )?;
    assert_eq!(transport.calls.borrow().len(), 1);
    let calls = transport.calls.borrow();
    let request = calls.first().ok_or("request")?;
    assert!(request.query.contains("orderBy: updatedAt"));
    assert_eq!(
        request.variables.pointer("/filter/team/key/eq"),
        Some(&serde_json::json!("ENG"))
    );
    assert_eq!(pass.result.api_consumption().consumed(), 1);
    assert_eq!(pass.result.api_consumption().remaining(), Some(2499));
    assert_eq!(
        pass.complexity
            .as_ref()
            .map(agent_supervisor::state::ApiConsumption::consumed),
        Some(850)
    );
    Ok(())
}

#[test]
fn malformed_and_incomplete_tickets_retain_previous_state() -> Result<(), Box<dyn Error>> {
    use agent_supervisor::digest::{DigestSnapshot, reconcile_snapshot};
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let previous = parse_response(COMPLETE, now.clone())?;
    let snapshot = DigestSnapshot {
        tickets: previous.tickets().to_vec(),
        ..DigestSnapshot::empty()
    };
    for (path, replacement) in [
        (
            "/data/issues/nodes/0/comments/pageInfo/hasNextPage",
            serde_json::json!(true),
        ),
        (
            "/data/issues/nodes/0/labels/pageInfo/hasNextPage",
            serde_json::json!(true),
        ),
        (
            "/data/issues/nodes/0/comments/nodes/0/user",
            serde_json::Value::Null,
        ),
        (
            "/data/issues/nodes/0/state/type",
            serde_json::json!("future-state"),
        ),
        (
            "/data/issues/nodes/0/updatedAt",
            serde_json::json!("yesterday"),
        ),
        (
            "/data/issues/nodes/0/identifier",
            serde_json::json!("ENG 42"),
        ),
        (
            "/data/issues/nodes/0/labels/nodes",
            serde_json::json!([{"name":"coord:DOT"},{"name":"coord:supervisor"}]),
        ),
        (
            "/data/issues/nodes/0/labels/nodes/0/name",
            serde_json::json!("coord:"),
        ),
        ("/data/issues/pageInfo/hasNextPage", serde_json::json!(true)),
        ("/data/issues/nodes/0", serde_json::Value::Null),
    ] {
        let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
        *body.pointer_mut(path).ok_or("fixture path")? = replacement;
        let result = parse_response(&body.to_string(), now.clone())?;
        assert!(result.is_partial(), "{path}");
        assert!(result.tickets().is_empty(), "{path}");
        let delta = reconcile_snapshot(&snapshot, &result);
        assert!(delta.new_events.is_empty(), "{path}");
        assert_eq!(delta.snapshot.tickets, snapshot.tickets, "{path}");
    }
    let partial = parse_response(include_str!("fixtures/linear/partial_errors.json"), now)?;
    assert!(partial.is_partial());
    assert!(partial.event_ids().is_empty());
    assert!(
        reconcile_snapshot(&snapshot, &partial)
            .new_events
            .is_empty()
    );
    Ok(())
}

#[test]
fn empty_response_and_invalid_protocol_are_distinct() -> Result<(), Box<dyn Error>> {
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let result = parse_response(
        r#"{"data":{"issues":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}"#,
        now.clone(),
    )?;
    assert!(!result.is_partial());
    assert!(result.tickets().is_empty());
    for body in [
        "",
        "not json",
        "null",
        "{}",
        r#"{"data":null}"#,
        r#"{"errors":null}"#,
        r#"{"data":{"issues":{"nodes":[]}}}"#,
    ] {
        assert!(parse_response(body, now.clone()).is_err(), "{body}");
    }
    Ok(())
}

#[test]
fn duplicate_ids_are_rejected_and_states_are_explicit() -> Result<(), Box<dyn Error>> {
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    for (raw, expected) in [
        ("triage", "triage"),
        ("backlog", "backlog"),
        ("unstarted", "todo"),
        ("started", "in_progress"),
        ("completed", "done"),
        ("canceled", "canceled"),
        ("duplicate", "canceled"),
    ] {
        let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
        *body
            .pointer_mut("/data/issues/nodes/0/state/type")
            .ok_or("state")? = serde_json::json!(raw);
        let result = parse_response(&body.to_string(), now.clone())?;
        assert_eq!(
            result.tickets().first().ok_or("ticket")?.state().as_str(),
            expected
        );
    }
    let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
    let comment = body
        .pointer("/data/issues/nodes/0/comments/nodes/0")
        .ok_or("comment")?
        .clone();
    body.pointer_mut("/data/issues/nodes/0/comments/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("comments")?
        .push(comment);
    assert!(parse_response(&body.to_string(), now.clone())?.is_partial());
    let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
    let ticket = body
        .pointer("/data/issues/nodes/0")
        .ok_or("ticket")?
        .clone();
    body.pointer_mut("/data/issues/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("tickets")?
        .push(ticket);
    assert!(parse_response(&body.to_string(), now).is_err());
    Ok(())
}

#[test]
fn edits_and_reordering_do_not_create_comment_events() -> Result<(), Box<dyn Error>> {
    use agent_supervisor::digest::{DigestSnapshot, reconcile_snapshot};
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let previous = parse_response(COMPLETE, now.clone())?;
    let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
    *body
        .pointer_mut("/data/issues/nodes/0/comments/nodes/0/updatedAt")
        .ok_or("updatedAt")? = serde_json::json!("2026-12-01T09:30:00Z");
    let current = parse_response(&body.to_string(), now)?;
    let snapshot = DigestSnapshot {
        tickets: previous.tickets().to_vec(),
        ..DigestSnapshot::empty()
    };
    assert!(
        reconcile_snapshot(&snapshot, &current)
            .new_events
            .is_empty()
    );
    let event = "linear:b6bfed59-57c4-458d-b954-5326e41066f2:comment=new-comment";
    let parsed: agent_supervisor::state::EventId = event.parse()?;
    assert_eq!(parsed.to_string(), event);
    for invalid in [
        "linear:id:comment=",
        "linear:id:comment=x:extra",
        "linear::comment=x",
    ] {
        assert!(invalid.parse::<agent_supervisor::state::EventId>().is_err());
    }
    Ok(())
}

#[test]
fn polling_and_all_observed_budgets_are_honored() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?;
    let start = Timestamp::parse("2026-12-01T10:00:00Z")?;
    let transport = RecordingTransport::complete();
    let previous = digest_linear(&config, None, start, &transport)?;
    let skipped = digest_linear(
        &config,
        Some(&previous),
        Timestamp::parse("2026-12-01T10:01:59Z")?,
        &transport,
    )?;
    assert_eq!(transport.calls.borrow().len(), 1);
    assert_eq!(skipped.result.api_consumption().consumed(), 0);
    let skipped: agent_supervisor::linear::LinearPass =
        serde_json::from_str(&serde_json::to_string(&skipped)?)?;
    let _ = digest_linear(
        &config,
        Some(&skipped),
        Timestamp::parse("2026-12-01T10:02:00Z")?,
        &transport,
    )?;
    assert_eq!(transport.calls.borrow().len(), 2);
    for (name, value) in [
        ("X-RateLimit-Requests-Remaining", "499"),
        ("X-RateLimit-Complexity-Remaining", "1"),
        ("X-RateLimit-Endpoint-Requests-Remaining", "0"),
    ] {
        let mut limited = RecordingTransport::complete();
        limited.response.headers.insert(
            "X-RateLimit-Endpoint-Requests-Limit".to_owned(),
            "100".to_owned(),
        );
        limited
            .response
            .headers
            .insert(name.to_owned(), value.to_owned());
        let previous = digest_linear(
            &config,
            None,
            Timestamp::parse("2026-12-01T10:00:00Z")?,
            &limited,
        )?;
        assert!(
            agent_supervisor::digest::is_rate_limit_skipped(&previous.result),
            "{name}"
        );
        let skipped = digest_linear(
            &config,
            Some(&previous),
            Timestamp::parse("2026-12-01T10:10:00Z")?,
            &limited,
        )?;
        assert_eq!(limited.calls.borrow().len(), 1, "{name}");
        assert!(skipped.result.event_ids().is_empty());
    }
    Ok(())
}

#[test]
fn retry_after_and_epoch_millisecond_reset_are_respected() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?;
    let mut transport = RecordingTransport::complete();
    transport.response.status_code = 429;
    transport.response.body = include_str!("fixtures/linear/rate_limited.json").to_owned();
    transport
        .response
        .headers
        .insert("Retry-After".to_owned(), "900".to_owned());
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
        &transport,
    )?;
    assert_eq!(
        pass.result
            .api_consumption()
            .next_poll_at()
            .map(Timestamp::as_str),
        Some("2026-12-01T10:15:00Z")
    );
    let _ = digest_linear(
        &config,
        Some(&pass),
        Timestamp::parse("2026-12-01T10:14:59Z")?,
        &transport,
    )?;
    assert_eq!(transport.calls.borrow().len(), 1);
    transport.response.status_code = 200;
    transport.response.body = COMPLETE.to_owned();
    let resumed = digest_linear(
        &config,
        Some(&pass),
        Timestamp::parse("2026-12-01T10:15:00Z")?,
        &transport,
    )?;
    assert!(!resumed.result.is_partial());
    assert_eq!(transport.calls.borrow().len(), 2);
    transport.response.headers.insert(
        "X-RateLimit-Requests-Reset".to_owned(),
        "1796119800001".to_owned(),
    );
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
        &transport,
    )?;
    assert_eq!(
        pass.result
            .api_consumption()
            .reset_at()
            .map(Timestamp::as_str),
        Some("2026-12-01T10:10:01Z")
    );
    Ok(())
}

#[test]
fn missing_complexity_is_unknown_and_invalid_headers_are_errors() -> Result<(), Box<dyn Error>> {
    let config = LinearConfig::new("ENG".to_owned())?;
    let now = Timestamp::parse("2026-12-01T10:00:00Z")?;
    let mut transport = RecordingTransport::complete();
    transport.response.headers.clear();
    let pass = digest_linear(&config, None, now.clone(), &transport)?;
    assert!(pass.complexity.is_none());
    assert_eq!(pass.result.api_consumption().remaining(), None);
    for (header, value) in [
        ("X-Complexity", "nan"),
        ("Retry-After", "-1"),
        ("X-RateLimit-Requests-Limit", "0"),
        ("X-RateLimit-Requests-Remaining", "2501"),
    ] {
        let mut broken = RecordingTransport::complete();
        broken
            .response
            .headers
            .insert(header.to_owned(), value.to_owned());
        assert!(digest_linear(&config, None, now.clone(), &broken).is_err());
    }
    transport.response.status_code = 401;
    assert!(digest_linear(&config, None, now, &transport).is_err());
    Ok(())
}

use agent_supervisor::linear::LinearCliTransport;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Result<Self, Box<dyn Error>> {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-linear-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn script(&self, name: &str, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.0.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cli_transport_uses_documented_arguments_and_preserves_partial_errors()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let script = format!(
        r#"
[ "$1" = api ] || exit 2
[ "$3" = --variables-json ] || exit 2
[ "$4" = '{{"filter":{{"team":{{"key":{{"eq":"ENG"}}}}}}}}' ] || exit 2
[ "$5" = --no-input ] || exit 2
[ "$6" = --workspace ] || exit 2
[ "$7" = example ] || exit 2
[ "$LINEAR_IGNORE_ENV_FILE" = 1 ] || exit 2
[ "$#" = 7 ] || exit 2
cat <<'LINEAR_RESPONSE'
{COMPLETE}
LINEAR_RESPONSE
"#
    );
    let binary = dir.script("linear", &script)?;
    let config = LinearConfig::new("ENG".to_owned())?.with_workspace("example".to_owned())?;
    let transport = LinearCliTransport::with_binary(binary, Duration::from_secs(2));
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
        &transport,
    )?;
    assert_eq!(pass.result.tickets().len(), 1);
    assert!(pass.complexity.is_none());
    for (name, body, stream, status) in [
        (
            "partial",
            include_str!("fixtures/linear/partial_errors.json"),
            "",
            1,
        ),
        (
            "limited",
            include_str!("fixtures/linear/rate_limited.json"),
            " >&2",
            5,
        ),
    ] {
        let binary = dir.script(
            name,
            &format!("cat{stream} <<'LINEAR_RESPONSE'\n{body}\nLINEAR_RESPONSE\nexit {status}"),
        )?;
        let transport = LinearCliTransport::with_binary(binary, Duration::from_secs(2));
        let pass = digest_linear(
            &config,
            None,
            Timestamp::parse("2026-12-01T10:00:00Z")?,
            &transport,
        )?;
        assert!(pass.result.is_partial());
        assert!(pass.result.event_ids().is_empty());
    }
    Ok(())
}

#[test]
fn cli_transport_fails_explicitly_and_kills_a_timed_out_child() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let request = LinearConfig::new("ENG".to_owned())?.request();
    for (name, script) in [
        ("auth", "exit 4"),
        ("network", "exit 5"),
        ("invalid", "printf 'broken json'"),
        ("empty", "exit 0"),
    ] {
        let binary = dir.script(name, script)?;
        assert!(
            LinearCliTransport::with_binary(binary, Duration::from_secs(2))
                .execute(&request)
                .is_err()
        );
    }
    assert!(
        LinearCliTransport::with_binary(dir.0.join("missing"), Duration::from_secs(2))
            .execute(&request)
            .is_err()
    );
    let pid_path = dir.0.join("pid");
    let binary = dir.script(
        "timeout",
        &format!(
            "printf '%s' \"$$\" > '{}'\nexec /bin/sleep 10",
            pid_path.display()
        ),
    )?;
    let start = Instant::now();
    let result = LinearCliTransport::with_binary(binary, Duration::from_secs(1)).execute(&request);
    assert!(result.is_err());
    assert!(start.elapsed() < Duration::from_secs(4));
    let pid = fs::read_to_string(pid_path)?;
    assert!(
        !Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn standalone_command_and_run_flags_are_usable() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let _ = dir.script(
        "linear",
        &format!("cat <<'LINEAR_RESPONSE'\n{COMPLETE}\nLINEAR_RESPONSE"),
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["digest-linear", "--team", "ENG", "--json"])
        .env("PATH", format!("{}:/usr/bin:/bin", dir.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pass: agent_supervisor::linear::LinearPass = serde_json::from_slice(&output.stdout)?;
    assert_eq!(pass.result.tickets().len(), 1);
    let _ = dir.script(
        "herdr",
        &format!(
            "cat <<'HERDR_RESPONSE'\n{}\nHERDR_RESPONSE",
            include_str!("fixtures/herdr/snapshot_no_agents.json")
        ),
    )?;
    let _ = dir.script("codexbar", "exit 1")?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--linear-team",
            "ENG",
            "--dry-run",
            "--json",
            "--state-dir",
        ])
        .arg(&dir.0)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: agent_supervisor::run::RunReport = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report.status,
        agent_supervisor::run::RunStatus::BaselineInitialized
    );
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--repo",
            "owner/repo",
            "--linear-team",
            "ENG",
            "--dry-run",
        ])
        .output()?;
    assert!(!output.status.success());
    Ok(())
}

#[test]
fn supervisor_deduplicates_comments_and_obsoletes_them_after_dot_transfer()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor::{
        herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
        linear::LinearAdapterSource,
        route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
        run::{DisabledWakeupDispatcher, HerdrSource, KIND_TICKET_COMMENT, RunStatus, run_pass},
        store::{RunMode, StateStore},
    };
    struct Herdr;
    impl HerdrSource for Herdr {
        fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
            parse_snapshot_str(include_str!("fixtures/herdr/snapshot_no_agents.json"))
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
    use agent_supervisor::{linear::LinearAdapterSource, run::AdapterSource};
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
            agent_supervisor::digest::is_rate_limit_skipped(&pass.result),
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
    use agent_supervisor::{linear::LinearAdapterSource, run::AdapterSource, state::AdapterResult};
    let mut transport = RecordingTransport::complete();
    transport.response.status_code = 429;
    transport.response.body = include_str!("fixtures/linear/rate_limited.json").to_owned();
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
    use agent_supervisor::{linear::LinearAdapterSource, run::AdapterSource, state::AdapterResult};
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
    use agent_supervisor::state::ApiConsumption;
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
