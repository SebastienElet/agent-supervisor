use std::{
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use agent_supervisor::{
    herdr::{
        AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrError, HerdrId, HerdrSnapshot,
        HerdrSnapshotInput, HerdrSnapshotReader, MAX_SNAPSHOT_BYTES, READ_ONLY_ARGS,
        SnapshotCounters, parse_snapshot, parse_snapshot_str,
    },
    state::{NonEmptyText, SCHEMA_VERSION, ValidationError},
};
use serde_json::{Map, Value, json};

mod support;

const MIXED_FIXTURE: &str = include_str!("fixtures/herdr/snapshot_mixed_statuses.json");
const NO_AGENTS_FIXTURE: &str = include_str!("fixtures/herdr/snapshot_no_agents.json");
const ERROR_FIXTURE: &str = include_str!("fixtures/herdr/error_response.json");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("agent-supervisor-herdr-{label}-{pid}-{seq}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_executable(dir: &Path, name: &str, body: &str) -> Result<PathBuf, Box<dyn Error>> {
    let path = dir.join(name);
    support::write_executable(&path, body)?;
    Ok(path)
}

fn parse_fixture_json(raw: &str) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_str(raw)?)
}

fn snapshot_map_mut(payload: &mut Value) -> Result<&mut Map<String, Value>, Box<dyn Error>> {
    payload
        .get_mut("result")
        .and_then(|v| v.get_mut("snapshot"))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "expected result.snapshot JSON object".into())
}

fn set_snapshot_field(
    payload: &mut Value,
    field: &str,
    value: Value,
) -> Result<(), Box<dyn Error>> {
    snapshot_map_mut(payload)?.insert(field.to_owned(), value);
    Ok(())
}

fn set_snapshot_item_field(
    payload: &mut Value,
    collection: &str,
    index: usize,
    field: &str,
    value: Value,
) -> Result<(), Box<dyn Error>> {
    snapshot_map_mut(payload)?
        .get_mut(collection)
        .and_then(Value::as_array_mut)
        .and_then(|items| items.get_mut(index))
        .and_then(Value::as_object_mut)
        .ok_or("expected target object in snapshot array")?
        .insert(field.to_owned(), value);
    Ok(())
}

fn sample_agent(
    terminal_id: &str,
    pane_id: &str,
    status: AgentStatus,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        issue_key: None,
        workspace_id: HerdrId::parse("w1")?,
        tab_id: HerdrId::parse("w1:t1")?,
        pane_id: HerdrId::parse(pane_id)?,
        agent: Some(NonEmptyText::parse("codex")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq: 1,
        completion_seq: None,
    }))
}

#[test]
fn herdr_id_and_agent_status_validate_strictly() -> Result<(), Box<dyn Error>> {
    for valid_id in ["w1", "w1:t1", "w1:p1", "term_66299a58b1c74dc", "ws.main-1"] {
        assert_eq!(HerdrId::parse(valid_id)?.as_str(), valid_id);
    }
    for invalid_id in ["", " w1", "w1 ", "w1 t1", "w1\nt1", "w1\0t1"] {
        assert!(matches!(
            HerdrId::parse(invalid_id),
            Err(ValidationError::InvalidField {
                field: "herdr_id",
                ..
            })
        ));
    }
    let too_long = "a".repeat(129);
    assert!(matches!(
        HerdrId::parse(too_long),
        Err(ValidationError::InvalidField {
            field: "herdr_id",
            ..
        })
    ));

    for (raw, expected) in [
        ("idle", AgentStatus::Idle),
        ("working", AgentStatus::Working),
        ("blocked", AgentStatus::Blocked),
        ("done", AgentStatus::Done),
        ("unknown", AgentStatus::Unknown),
    ] {
        let parsed: AgentStatus = raw.parse()?;
        assert_eq!(parsed, expected);
        assert_eq!(parsed.as_str(), raw);
        assert_eq!(parsed.to_string(), raw);
    }
    for invalid_status in ["", "IDLE", "running", "error", " idle"] {
        assert!(matches!(
            invalid_status.parse::<AgentStatus>(),
            Err(ValidationError::InvalidField {
                field: "agent_status",
                ..
            })
        ));
    }
    Ok(())
}

#[test]
fn parses_recorded_mixed_snapshot_with_all_statuses_counters_and_redaction()
-> Result<(), Box<dyn Error>> {
    let snapshot = parse_snapshot_str(MIXED_FIXTURE)?;

    assert_eq!(snapshot.schema_version(), SCHEMA_VERSION);
    assert_eq!(snapshot.herdr_version().as_str(), "0.9.5");
    assert_eq!(snapshot.protocol().get(), 22);

    let counters = snapshot.counters();
    assert_eq!(counters.workspaces(), 2);
    assert_eq!(counters.tabs(), 3);
    assert_eq!(counters.panes(), 6);
    assert_eq!(counters.agents(), 5);
    assert_eq!(counters.idle(), 1);
    assert_eq!(counters.working(), 1);
    assert_eq!(counters.blocked(), 1);
    assert_eq!(counters.done(), 1);
    assert_eq!(counters.unknown(), 1);
    assert_eq!(counters.count_for(AgentStatus::Idle), 1);
    assert_eq!(counters.count_for(AgentStatus::Working), 1);
    assert_eq!(counters.count_for(AgentStatus::Blocked), 1);
    assert_eq!(counters.count_for(AgentStatus::Done), 1);
    assert_eq!(counters.count_for(AgentStatus::Unknown), 1);

    let ordered_panes: Vec<&str> = snapshot
        .agents()
        .iter()
        .map(|agent| agent.pane_id().as_str())
        .collect();
    assert_eq!(
        ordered_panes,
        vec!["w1:p1", "w1:p2", "w2:p1", "w2:p2", "w2:p3"]
    );

    let blocked = snapshot
        .agent_by_pane(&HerdrId::parse("w1:p1")?)
        .ok_or("missing agent w1:p1")?;
    assert_eq!(blocked.terminal_id().as_str(), "term_0001");
    assert_eq!(blocked.workspace_id().as_str(), "w1");
    assert_eq!(blocked.tab_id().as_str(), "w1:t1");
    assert_eq!(blocked.agent().map(NonEmptyText::as_str), Some("codex"));
    assert_eq!(blocked.status(), AgentStatus::Blocked);
    assert!(!blocked.focused());
    assert_eq!(blocked.revision(), 12);
    assert_eq!(blocked.state_change_seq(), 288);
    assert_eq!(blocked.completion_seq(), None);

    let working = snapshot
        .agent_by_terminal(&HerdrId::parse("term_0004")?)
        .ok_or("missing agent term_0004")?;
    assert_eq!(working.status(), AgentStatus::Working);
    assert!(working.focused());
    assert_eq!(working.state_change_seq(), 310);

    let idle = snapshot
        .agent_by_terminal(&HerdrId::parse("term_0005")?)
        .ok_or("missing agent term_0005")?;
    assert_eq!(idle.agent().map(NonEmptyText::as_str), Some("claude"));
    assert_eq!(idle.completion_seq(), Some(305));

    let unknown = snapshot
        .agent_by_terminal(&HerdrId::parse("term_0006")?)
        .ok_or("missing agent term_0006")?;
    assert_eq!(unknown.agent(), None);
    assert_eq!(unknown.status(), AgentStatus::Unknown);
    assert_eq!(unknown.state_change_seq(), 0);
    assert_eq!(unknown.completion_seq(), None);

    let encoded = serde_json::to_string(&snapshot)?;
    for excluded in [
        "SENSITIVE_PROMPT_SHOULD_NOT_LEAK",
        "/tmp/example",
        "workspace-alpha",
        "agent-idle",
    ] {
        assert!(
            !encoded.contains(excluded),
            "normalized snapshot leaked excluded datum `{excluded}`: {encoded}"
        );
    }

    let decoded: HerdrSnapshot = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, snapshot);

    Ok(())
}

#[test]
fn parses_recorded_snapshot_with_zero_agents_legitimately() -> Result<(), Box<dyn Error>> {
    let snapshot = parse_snapshot_str(NO_AGENTS_FIXTURE)?;

    assert_eq!(snapshot.schema_version(), SCHEMA_VERSION);
    assert!(snapshot.agents().is_empty());
    assert_eq!(snapshot.counters().workspaces(), 1);
    assert_eq!(snapshot.counters().tabs(), 1);
    assert_eq!(snapshot.counters().panes(), 1);
    assert_eq!(snapshot.counters().agents(), 0);
    assert_eq!(snapshot.counters().idle(), 0);
    assert_eq!(snapshot.counters().working(), 0);
    assert_eq!(snapshot.counters().blocked(), 0);
    assert_eq!(snapshot.counters().done(), 0);
    assert_eq!(snapshot.counters().unknown(), 0);

    Ok(())
}

#[test]
fn rejects_empty_invalid_utf8_malformed_oversized_and_api_error_payloads() {
    assert!(matches!(
        parse_snapshot(b""),
        Err(HerdrError::EmptySnapshot)
    ));
    assert!(matches!(
        parse_snapshot(b"   \n\t  "),
        Err(HerdrError::EmptySnapshot)
    ));
    assert!(matches!(
        parse_snapshot(&[0xff, 0xfe]),
        Err(HerdrError::InvalidUtf8(_))
    ));
    assert!(matches!(
        parse_snapshot_str("{\"id\":\"cli:api:snapshot\","),
        Err(HerdrError::InvalidJson(_))
    ));
    assert!(matches!(
        parse_snapshot_str("not json at all"),
        Err(HerdrError::InvalidJson(_))
    ));

    let oversized = vec![b' '; MAX_SNAPSHOT_BYTES + 1];
    assert!(matches!(
        parse_snapshot(&oversized),
        Err(HerdrError::OutputTooLarge {
            limit: MAX_SNAPSHOT_BYTES
        })
    ));

    let api_err = parse_snapshot_str(ERROR_FIXTURE);
    assert!(matches!(
        api_err,
        Err(HerdrError::ApiError { ref code, ref message })
            if code == "server_unavailable" && message == "herdr server is not running"
    ));

    let wrong_type = json!({
        "id": "cli:api:snapshot",
        "result": {
            "type": "capabilities",
            "snapshot": null
        }
    });
    assert!(matches!(
        parse_snapshot_str(&wrong_type.to_string()),
        Err(HerdrError::UnexpectedResponseType { ref found }) if found == "capabilities"
    ));

    let neither = json!({ "id": "cli:api:snapshot" });
    assert!(matches!(
        parse_snapshot_str(&neither.to_string()),
        Err(HerdrError::InvalidSnapshot { .. })
    ));

    let both = json!({
        "id": "cli:api:snapshot",
        "result": { "type": "session_snapshot", "snapshot": {} },
        "error": { "code": "boom", "message": "conflict" }
    });
    assert!(matches!(
        parse_snapshot_str(&both.to_string()),
        Err(HerdrError::InvalidSnapshot { .. })
    ));
}

#[test]
fn rejects_invalid_agent_fields_and_missing_required_sections() -> Result<(), Box<dyn Error>> {
    let mut bad_status = parse_fixture_json(MIXED_FIXTURE)?;
    set_snapshot_item_field(
        &mut bad_status,
        "agents",
        0,
        "agent_status",
        json!("running"),
    )?;
    assert!(matches!(
        parse_snapshot_str(&bad_status.to_string()),
        Err(HerdrError::InvalidJson(_))
    ));

    let mut empty_agent = parse_fixture_json(MIXED_FIXTURE)?;
    set_snapshot_item_field(&mut empty_agent, "agents", 0, "agent", json!(""))?;
    assert!(matches!(
        parse_snapshot_str(&empty_agent.to_string()),
        Err(HerdrError::Validation(ValidationError::InvalidField { .. }))
    ));

    let mut zero_protocol = parse_fixture_json(NO_AGENTS_FIXTURE)?;
    set_snapshot_field(&mut zero_protocol, "protocol", json!(0))?;
    assert!(matches!(
        parse_snapshot_str(&zero_protocol.to_string()),
        Err(HerdrError::Validation(ValidationError::InvalidField {
            field: "protocol",
            ..
        }))
    ));

    let mut missing_agents = parse_fixture_json(NO_AGENTS_FIXTURE)?;
    snapshot_map_mut(&mut missing_agents)?.remove("agents");
    assert!(matches!(
        parse_snapshot_str(&missing_agents.to_string()),
        Err(HerdrError::InvalidJson(_))
    ));

    Ok(())
}

#[test]
fn rejects_inconsistent_topology_counts_and_cross_references() -> Result<(), Box<dyn Error>> {
    let mut dup_agent = parse_fixture_json(MIXED_FIXTURE)?;
    set_snapshot_item_field(
        &mut dup_agent,
        "agents",
        1,
        "terminal_id",
        json!("term_0004"),
    )?;
    assert!(matches!(
        parse_snapshot_str(&dup_agent.to_string()),
        Err(HerdrError::InvalidSnapshot { .. }
            | HerdrError::Validation(ValidationError::DuplicateIdentifier { .. }))
    ));

    let mut orphan_agent = parse_fixture_json(MIXED_FIXTURE)?;
    set_snapshot_item_field(&mut orphan_agent, "agents", 0, "pane_id", json!("w99:p99"))?;
    assert!(matches!(
        parse_snapshot_str(&orphan_agent.to_string()),
        Err(HerdrError::InvalidSnapshot { .. })
    ));

    let mut status_mismatch = parse_fixture_json(MIXED_FIXTURE)?;
    set_snapshot_item_field(
        &mut status_mismatch,
        "agents",
        0,
        "agent_status",
        json!("done"),
    )?;
    assert!(matches!(
        parse_snapshot_str(&status_mismatch.to_string()),
        Err(HerdrError::InvalidSnapshot { .. })
    ));

    let mut bad_ws_count = parse_fixture_json(NO_AGENTS_FIXTURE)?;
    set_snapshot_item_field(&mut bad_ws_count, "workspaces", 0, "pane_count", json!(2))?;
    assert!(matches!(
        parse_snapshot_str(&bad_ws_count.to_string()),
        Err(HerdrError::InvalidSnapshot { .. })
    ));

    let mut orphan_tab = parse_fixture_json(NO_AGENTS_FIXTURE)?;
    set_snapshot_item_field(&mut orphan_tab, "tabs", 0, "workspace_id", json!("w999"))?;
    assert!(matches!(
        parse_snapshot_str(&orphan_tab.to_string()),
        Err(HerdrError::InvalidSnapshot { .. })
    ));

    let mut bad_tab_count = parse_fixture_json(NO_AGENTS_FIXTURE)?;
    set_snapshot_item_field(&mut bad_tab_count, "tabs", 0, "pane_count", json!(0))?;
    assert!(matches!(
        parse_snapshot_str(&bad_tab_count.to_string()),
        Err(HerdrError::InvalidSnapshot { .. })
    ));

    let mut wrong_active_tab = parse_fixture_json(MIXED_FIXTURE)?;
    set_snapshot_item_field(
        &mut wrong_active_tab,
        "workspaces",
        0,
        "active_tab_id",
        json!("w2:t1"),
    )?;
    assert!(matches!(
        parse_snapshot_str(&wrong_active_tab.to_string()),
        Err(HerdrError::InvalidSnapshot { .. })
    ));

    let mut bad_focus = parse_fixture_json(NO_AGENTS_FIXTURE)?;
    set_snapshot_field(&mut bad_focus, "focused_pane_id", json!("w1:p999"))?;
    assert!(matches!(
        parse_snapshot_str(&bad_focus.to_string()),
        Err(HerdrError::InvalidSnapshot { .. })
    ));

    Ok(())
}

#[test]
fn normalized_herdr_snapshot_rejects_bad_schema_counters_and_unknown_fields()
-> Result<(), Box<dyn Error>> {
    let agent = sample_agent("term_1", "w1:p1", AgentStatus::Working)?;
    let protocol = NonZeroU32::new(22).ok_or("protocol must be non-zero")?;

    let wrong_schema = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: 2,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: SnapshotCounters {
            workspaces: 1,
            tabs: 1,
            panes: 1,
            agents: 1,
            idle: 0,
            working: 1,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: vec![agent.clone()],
    });
    assert!(matches!(
        wrong_schema,
        Err(ValidationError::UnsupportedSchemaVersion {
            found: 2,
            expected: SCHEMA_VERSION,
        })
    ));

    let bad_counters = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: SnapshotCounters {
            workspaces: 1,
            tabs: 1,
            panes: 1,
            agents: 1,
            idle: 1,
            working: 0,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: vec![agent.clone()],
    });
    assert!(matches!(
        bad_counters,
        Err(ValidationError::InvalidCombination { .. })
    ));

    let small_topology = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: SnapshotCounters {
            workspaces: 0,
            tabs: 1,
            panes: 1,
            agents: 1,
            idle: 0,
            working: 1,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: vec![agent],
    });
    assert!(matches!(
        small_topology,
        Err(ValidationError::InvalidCombination { .. })
    ));

    let valid = parse_snapshot_str(NO_AGENTS_FIXTURE)?;
    let mut serialized: Value = serde_json::to_value(&valid)?;
    serialized
        .as_object_mut()
        .ok_or("expected JSON object")?
        .insert("unexpected".to_owned(), json!(true));
    assert!(serde_json::from_value::<HerdrSnapshot>(serialized).is_err());

    Ok(())
}

#[test]
fn normalized_herdr_snapshot_rejects_duplicate_terminal_and_pane_ids() -> Result<(), Box<dyn Error>>
{
    let protocol = NonZeroU32::new(22).ok_or("protocol must be non-zero")?;
    let two_working = SnapshotCounters {
        workspaces: 1,
        tabs: 1,
        panes: 2,
        agents: 2,
        idle: 0,
        working: 2,
        blocked: 0,
        done: 0,
        unknown: 0,
    };

    let dup_terminal = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: two_working,
        agents: vec![
            sample_agent("term_1", "w1:p1", AgentStatus::Working)?,
            sample_agent("term_1", "w1:p2", AgentStatus::Working)?,
        ],
    });
    assert!(matches!(
        dup_terminal,
        Err(ValidationError::DuplicateIdentifier {
            kind: "terminal",
            ..
        })
    ));

    let dup_pane = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: two_working,
        agents: vec![
            sample_agent("term_1", "w1:p1", AgentStatus::Working)?,
            sample_agent("term_2", "w1:p1", AgentStatus::Working)?,
        ],
    });
    assert!(matches!(
        dup_pane,
        Err(ValidationError::DuplicateIdentifier { kind: "pane", .. })
    ));

    Ok(())
}

#[test]
fn replacing_stub_does_not_execute_an_inode_still_open_for_writing() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("replace-stub")?;
    let stub = write_executable(dir.path(), "stub", "#!/bin/sh\nexit 1\n")?;
    let writer = fs::OpenOptions::new().write(true).open(&stub)?;

    write_executable(dir.path(), "stub", "#!/bin/sh\nprintf 'ready'\n")?;
    let output = std::process::Command::new(&stub).output();
    assert!(
        output.as_ref().is_ok_and(|output| {
            output.status.success() && output.stdout == b"ready" && output.stderr.is_empty()
        }),
        "stub must execute while the previous inode has a writer: {output:?}"
    );
    drop(writer);
    Ok(())
}

#[test]
fn failed_stub_publication_preserves_destination_and_removes_staging() -> Result<(), Box<dyn Error>>
{
    let dir = TempDir::new("failed-stub")?;
    let destination = dir.path().join("existing-directory");
    fs::create_dir(&destination)?;
    let existing = destination.join("keep");
    fs::write(&existing, "unchanged")?;

    assert!(support::write_executable(&destination, "#!/bin/sh\nexit 0\n").is_err());
    assert_eq!(fs::read_to_string(existing)?, "unchanged");
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    assert_eq!(fs::read_dir(destination)?.count(), 1);
    Ok(())
}

#[test]
fn reader_invokes_only_api_snapshot_and_reads_recorded_output() -> Result<(), Box<dyn Error>> {
    assert_eq!(READ_ONLY_ARGS, ["api", "snapshot"]);

    let dir = TempDir::new("readonly-ok")?;
    let args_log = dir.path().join("args.log");
    let fixture_file = dir.path().join("snapshot.json");
    fs::write(&fixture_file, MIXED_FIXTURE)?;

    let script = format!(
        "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$#\" > '{}'\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >> '{}'; done\ncat > /dev/null\ncat '{}'\n",
        args_log.display(),
        args_log.display(),
        fixture_file.display()
    );
    let stub = write_executable(dir.path(), "herdr-stub", &script)?;

    let reader = HerdrSnapshotReader::with_program(&stub);
    assert_eq!(reader.program(), stub.as_path());
    let snapshot = reader.read_snapshot()?;
    assert_eq!(snapshot.counters().agents(), 5);
    assert_eq!(snapshot.counters().working(), 1);
    assert_eq!(snapshot.counters().blocked(), 1);

    let recorded = fs::read_to_string(&args_log)?;
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(lines, vec!["2", "api", "snapshot"]);

    Ok(())
}

#[test]
fn reader_reports_explicit_errors_for_empty_truncated_error_and_nonzero_exit()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("failures")?;

    let empty_stub = write_executable(dir.path(), "empty", "#!/bin/sh\nexit 0\n")?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&empty_stub).read_snapshot(),
        Err(HerdrError::EmptySnapshot)
    ));

    let truncated_stub = write_executable(
        dir.path(),
        "truncated",
        "#!/bin/sh\nprintf '{\"id\":\"cli:api:snapshot\",\"result\":{'\nexit 0\n",
    )?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&truncated_stub).read_snapshot(),
        Err(HerdrError::InvalidJson(_))
    ));

    let error_file = dir.path().join("error.json");
    fs::write(&error_file, ERROR_FIXTURE)?;
    let api_err_stub = write_executable(
        dir.path(),
        "api-error",
        &format!("#!/bin/sh\ncat '{}'\nexit 0\n", error_file.display()),
    )?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&api_err_stub).read_snapshot(),
        Err(HerdrError::ApiError { ref code, .. }) if code == "server_unavailable"
    ));

    let api_err_nonzero = write_executable(
        dir.path(),
        "api-error-nonzero",
        &format!("#!/bin/sh\ncat '{}'\nexit 1\n", error_file.display()),
    )?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&api_err_nonzero).read_snapshot(),
        Err(HerdrError::ApiError { ref code, .. }) if code == "server_unavailable"
    ));

    let fail_stub = write_executable(
        dir.path(),
        "fail",
        "#!/bin/sh\necho 'socket not found' >&2\nexit 7\n",
    )?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&fail_stub).read_snapshot(),
        Err(HerdrError::CommandFailed {
            status_code: Some(7),
            ref stderr,
        }) if stderr.contains("socket not found")
    ));

    let missing = dir.path().join("does-not-exist");
    assert!(matches!(
        HerdrSnapshotReader::with_program(&missing).read_snapshot(),
        Err(HerdrError::SpawnFailed { .. })
    ));

    Ok(())
}

#[test]
fn reader_enforces_timeout_output_limit_and_config_validation() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("bounds")?;

    assert!(matches!(
        HerdrSnapshotReader::new().with_timeout(Duration::ZERO),
        Err(HerdrError::InvalidConfig {
            field: "timeout",
            ..
        })
    ));
    assert!(matches!(
        HerdrSnapshotReader::new().with_max_output_bytes(0),
        Err(HerdrError::InvalidConfig {
            field: "max_output_bytes",
            ..
        })
    ));

    let exact_file = dir.path().join("no_agents.json");
    fs::write(&exact_file, NO_AGENTS_FIXTURE)?;
    let exact_len = NO_AGENTS_FIXTURE.len();
    let exact_stub = write_executable(
        dir.path(),
        "exact",
        &format!("#!/bin/sh\ncat '{}'\n", exact_file.display()),
    )?;
    let exact_reader =
        HerdrSnapshotReader::with_program(&exact_stub).with_max_output_bytes(exact_len)?;
    assert_eq!(exact_reader.max_output_bytes(), exact_len);
    assert_eq!(exact_reader.read_snapshot()?.counters().agents(), 0);
    let one_short_reader =
        HerdrSnapshotReader::with_program(&exact_stub).with_max_output_bytes(exact_len - 1)?;
    assert!(matches!(
        one_short_reader.read_snapshot(),
        Err(HerdrError::OutputTooLarge { limit }) if limit == exact_len - 1
    ));

    let big_stub = write_executable(
        dir.path(),
        "oversized",
        "#!/bin/sh\ndd if=/dev/zero bs=1024 count=8 2>/dev/null | tr '\\0' 'a'\n",
    )?;
    let bounded_reader = HerdrSnapshotReader::with_program(&big_stub).with_max_output_bytes(512)?;
    assert!(matches!(
        bounded_reader.read_snapshot(),
        Err(HerdrError::OutputTooLarge { limit: 512 })
    ));

    let slow_stub = write_executable(dir.path(), "slow", "#!/bin/sh\nexec sleep 10\n")?;
    let timeout = Duration::from_millis(120);
    let fast_timeout_reader =
        HerdrSnapshotReader::with_program(&slow_stub).with_timeout(timeout)?;
    assert_eq!(fast_timeout_reader.timeout(), timeout);
    let started = Instant::now();
    let result = fast_timeout_reader.read_snapshot();
    let elapsed = started.elapsed();
    assert!(matches!(
        result,
        Err(HerdrError::TimedOut { timeout: actual }) if actual == timeout
    ));
    assert!(
        elapsed < Duration::from_secs(2),
        "timed-out child wait took too long: {elapsed:?}"
    );

    Ok(())
}

#[test]
fn reader_correlates_live_issue_worktrees_using_local_git_without_retaining_paths()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("issue-sessions")?;
    let checkout = tmp.path().join("checkout");
    fs::create_dir(&checkout)?;
    for args in [
        vec!["init", "--quiet", "--initial-branch", "issue-11-status"],
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/acme-corp/service.git",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&checkout)
                .args(args)
                .status()?
                .success()
        );
    }
    let mut raw: Value = serde_json::from_str(MIXED_FIXTURE)?;
    *raw.pointer_mut("/result/snapshot/workspaces/0/worktree/checkout_path")
        .ok_or("checkout path")? = json!(checkout);
    let fixture = tmp.path().join("snapshot.json");
    fs::write(&fixture, serde_json::to_vec(&raw)?)?;
    let program = tmp.path().join("herdr");
    support::write_executable(
        &program,
        &format!("#!/bin/sh\n/bin/cat '{}'\n", fixture.display()),
    )?;
    let reader = HerdrSnapshotReader::with_program(program);
    let snapshot = reader.read_snapshot()?;
    assert_eq!(
        snapshot
            .active_issue_sessions()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["acme-corp/service#11"]
    );
    let blocked_agent = snapshot
        .agent_by_terminal(&HerdrId::parse("term_0001")?)
        .ok_or("blocked agent")?;
    assert_eq!(
        blocked_agent
            .issue_key()
            .map(ToString::to_string)
            .as_deref(),
        Some("acme-corp/service#11")
    );
    let unrelated_agent = snapshot
        .agent_by_terminal(&HerdrId::parse("term_0004")?)
        .ok_or("unrelated agent")?;
    assert!(unrelated_agent.issue_key().is_none());
    let serialized = serde_json::to_string(&snapshot)?;
    assert!(!serialized.contains(checkout.to_str().ok_or("path")?));
    for (branch, remote) in [
        ("issue/11-status", "git@github.com:acme-corp/service.git"),
        (
            "issues/11-status",
            "ssh://git@github.com/acme-corp/service.git",
        ),
    ] {
        for args in [
            vec!["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
            vec!["remote", "set-url", "origin", remote],
        ] {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&checkout)
                    .args(args)
                    .status()?
                    .success()
            );
        }
        assert_eq!(
            reader.read_snapshot()?.active_issue_sessions(),
            snapshot.active_issue_sessions()
        );
    }
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(["symbolic-ref", "HEAD", "refs/heads/main"])
            .status()?
            .success()
    );
    let unlinked = reader.read_snapshot()?;
    assert!(unlinked.active_issue_sessions().is_empty());
    assert!(
        unlinked
            .agents()
            .iter()
            .all(|agent| agent.issue_key().is_none())
    );
    Ok(())
}
