use std::error::Error;
use std::num::NonZeroU32;

use agent_supervisor_domain::{
    HerdrId, NativeEventId, SESSION_EVENT_SCHEMA_VERSION, SafeErrorClass, SessionEventKind,
    SessionEventRecord, SessionEventRecordInput, SessionEventSource, SessionId, Timestamp,
};

#[test]
fn round_trips_all_five_event_kinds_with_valid_error_classes() -> Result<(), Box<dyn Error>> {
    let cases = [
        (SessionEventKind::Start, SafeErrorClass::None),
        (SessionEventKind::PermissionWait, SafeErrorClass::None),
        (
            SessionEventKind::ToolFailure,
            SafeErrorClass::ToolExecutionFailed,
        ),
        (SessionEventKind::ApiError, SafeErrorClass::RateLimit),
        (SessionEventKind::Stop, SafeErrorClass::None),
    ];

    for (index, (kind, error_class)) in cases.into_iter().enumerate() {
        let record = SessionEventRecord::new(SessionEventRecordInput {
            schema_version: SESSION_EVENT_SCHEMA_VERSION,
            event_id: NativeEventId::parse(format!("evt-{index}"))?,
            source: SessionEventSource::ClaudeCode,
            session: SessionId::parse("sess-01")?,
            terminal_id: Some(HerdrId::parse("term-1")?),
            attempt: NonZeroU32::new(1).ok_or("non-zero")?,
            timestamp: Timestamp::parse("2026-12-23T10:00:00Z")?,
            kind,
            error_class,
        })?;
        let json = serde_json::to_string(&record)?;
        let decoded: SessionEventRecord = serde_json::from_str(&json)?;
        assert_eq!(decoded, record);
    }
    Ok(())
}

#[test]
fn rejects_unknown_fields_and_invalid_error_class_combinations() {
    let with_prompt = r#"{
        "schema_version": 1,
        "event_id": "evt-1",
        "source": "claude_code",
        "session": "sess-1",
        "attempt": 1,
        "timestamp": "2026-12-23T10:00:00Z",
        "kind": "start",
        "error_class": "none",
        "prompt": "secret prompt"
    }"#;
    assert!(serde_json::from_str::<SessionEventRecord>(with_prompt).is_err());

    let with_args = r#"{
        "schema_version": 1,
        "event_id": "evt-1",
        "source": "claude_code",
        "session": "sess-1",
        "attempt": 1,
        "timestamp": "2026-12-23T10:00:00Z",
        "kind": "tool_failure",
        "error_class": "tool_execution_failed",
        "command_output": "raw stderr"
    }"#;
    assert!(serde_json::from_str::<SessionEventRecord>(with_args).is_err());

    let raw_error_class = r#"{
        "schema_version": 1,
        "event_id": "evt-1",
        "source": "claude_code",
        "session": "sess-1",
        "attempt": 1,
        "timestamp": "2026-12-23T10:00:00Z",
        "kind": "api_error",
        "error_class": "Bearer sk-secret-token"
    }"#;
    assert!(serde_json::from_str::<SessionEventRecord>(raw_error_class).is_err());

    let tool_failure_without_error = r#"{
        "schema_version": 1,
        "event_id": "evt-1",
        "source": "claude_code",
        "session": "sess-1",
        "attempt": 1,
        "timestamp": "2026-12-23T10:00:00Z",
        "kind": "tool_failure",
        "error_class": "none"
    }"#;
    assert!(serde_json::from_str::<SessionEventRecord>(tool_failure_without_error).is_err());

    let stop_with_error = r#"{
        "schema_version": 1,
        "event_id": "evt-1",
        "source": "claude_code",
        "session": "sess-1",
        "attempt": 1,
        "timestamp": "2026-12-23T10:00:00Z",
        "kind": "stop",
        "error_class": "rate_limit"
    }"#;
    assert!(serde_json::from_str::<SessionEventRecord>(stop_with_error).is_err());

    let zero_attempt = r#"{
        "schema_version": 1,
        "event_id": "evt-1",
        "source": "claude_code",
        "session": "sess-1",
        "attempt": 0,
        "timestamp": "2026-12-23T10:00:00Z",
        "kind": "start",
        "error_class": "none"
    }"#;
    assert!(serde_json::from_str::<SessionEventRecord>(zero_attempt).is_err());
}

#[test]
fn rejects_hostile_event_and_session_identifiers() {
    for bad in [
        "",
        ".hidden",
        "../escape",
        "a/b",
        "a\\b",
        "has space",
        "has\nnewline",
        "a..b",
        &"x".repeat(129),
    ] {
        assert!(NativeEventId::parse(bad).is_err(), "accepted {bad:?}");
        assert!(SessionId::parse(bad).is_err(), "accepted {bad:?}");
    }
}
