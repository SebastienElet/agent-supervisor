use agent_supervisor_domain::{NonEmptyText, SCHEMA_VERSION, ValidationError};
use agent_supervisor_process::herdr::{AgentStatus, HerdrId, HerdrSnapshot, parse_snapshot_str};

use super::support::{MIXED_FIXTURE, NO_AGENTS_FIXTURE, TestResult};

#[test]
fn herdr_id_and_agent_status_validate_strictly() -> TestResult {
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
fn parses_recorded_mixed_snapshot_with_all_statuses_counters_and_redaction() -> TestResult {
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
fn parses_recorded_snapshot_with_zero_agents_legitimately() -> TestResult {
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
