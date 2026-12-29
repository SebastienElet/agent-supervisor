use agent_supervisor_domain::ValidationError;
use agent_supervisor_process::herdr::{
    HerdrError, MAX_SNAPSHOT_BYTES, parse_snapshot, parse_snapshot_str,
};
use serde_json::json;

use super::support::{
    ERROR_FIXTURE, MIXED_FIXTURE, NO_AGENTS_FIXTURE, TestResult, parse_fixture_json,
    set_snapshot_field, set_snapshot_item_field, snapshot_map_mut,
};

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
fn rejects_invalid_agent_fields_and_missing_required_sections() -> TestResult {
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
fn rejects_inconsistent_topology_counts_and_cross_references() -> TestResult {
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
