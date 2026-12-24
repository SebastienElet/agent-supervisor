use std::{
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use agent_supervisor_domain::{NonEmptyText, SCHEMA_VERSION, ValidationError};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrError, HerdrId, HerdrSnapshot,
    HerdrSnapshotInput, HerdrSnapshotReader, MAX_SNAPSHOT_BYTES, READ_ONLY_ARGS, SnapshotCounters,
    parse_snapshot, parse_snapshot_str,
};
use serde_json::{Map, Value, json};

#[path = "../../../tests/support/mod.rs"]
mod support;

const MIXED_FIXTURE: &str =
    include_str!("../../../tests/fixtures/herdr/snapshot_mixed_statuses.json");
const NO_AGENTS_FIXTURE: &str =
    include_str!("../../../tests/fixtures/herdr/snapshot_no_agents.json");
const ERROR_FIXTURE: &str = include_str!("../../../tests/fixtures/herdr/error_response.json");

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
        repository: None,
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

#[path = "herdr/control.rs"]
mod control;

#[path = "herdr/reader.rs"]
mod reader;

#[path = "herdr/worktrees.rs"]
mod worktrees;
