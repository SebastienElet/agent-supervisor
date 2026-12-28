use std::{
    error::Error,
    fs,
    num::NonZeroU32,
    os::unix::fs::symlink,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{
    HerdrId, NativeEventId, SESSION_EVENT_SCHEMA_VERSION, SafeErrorClass, SessionEventKind,
    SessionEventRecord, SessionEventRecordInput, SessionEventSource, SessionId, Timestamp,
};
use agent_supervisor_store::{
    session_events::{
        ClaudeHookContext, HookParseOutcome, ReconciliationStatus, SessionEventConfig,
        SessionEventState, SessionObservation, SpoolContent, SpoolWriteOutcome, StoredSessionEvent,
        acknowledge_spool, parse_claude_hook_bytes, parse_local_record_bytes, read_spool,
        write_record,
    },
    store::{RunMode, StatePaths},
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agent-supervisor-session-events-{label}-{}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn non_zero(n: u32) -> Result<NonZeroU32, Box<dyn Error>> {
    NonZeroU32::new(n).ok_or_else(|| "expected non-zero attempt".into())
}

#[test]
fn claude_hook_redacts_prompts_arguments_and_output_before_persistence()
-> Result<(), Box<dyn Error>> {
    let root = temp_dir("redaction")?;
    let paths = StatePaths::new(&root, RunMode::Live);
    let ctx = ClaudeHookContext {
        event_id: None,
        session: None,
        terminal_id: Some(HerdrId::parse("term-1")?),
        attempt: non_zero(1)?,
        now: Timestamp::parse("2026-12-23T10:00:00Z")?,
    };

    let sensitive_prompt = "SECRET_PROMPT_DO_NOT_RETAIN";
    let sensitive_args = "SECRET_RAW_ARGUMENTS_curl_-H_Bearer_tok123";
    let sensitive_output = "SECRET_COMMAND_OUTPUT_password=hunter2";
    let sensitive_path = "/Users/private/secret-repo/transcript.jsonl";

    let raw_tool_failure = format!(
        r#"{{
            "hook_event_name": "PostToolUseFailure",
            "session_id": "claude-sess-1",
            "tool_name": "Bash",
            "tool_use_id": "toolu_01",
            "prompt": "{sensitive_prompt}",
            "tool_input": {{"command": "{sensitive_args}"}},
            "arguments": "{sensitive_args}",
            "command_output": "{sensitive_output}",
            "tool_response": "{sensitive_output}",
            "transcript_path": "{sensitive_path}",
            "cwd": "{sensitive_path}",
            "error": "command timed out after 30s: {sensitive_output}"
        }}"#
    );

    let HookParseOutcome::Record(record) =
        parse_claude_hook_bytes(raw_tool_failure.as_bytes(), &ctx)?
    else {
        return Err("expected normalized record".into());
    };
    assert_eq!(record.kind(), SessionEventKind::ToolFailure);
    assert_eq!(record.error_class(), SafeErrorClass::Timeout);
    assert_eq!(record.session().as_str(), "claude-sess-1");
    assert_eq!(record.terminal_id().map(HerdrId::as_str), Some("term-1"));

    let SpoolWriteOutcome::Written(path) = write_record(&paths, &record)? else {
        return Err("expected first write to succeed".into());
    };
    let persisted = fs::read_to_string(&path)?;
    for forbidden in [
        sensitive_prompt,
        sensitive_args,
        sensitive_output,
        sensitive_path,
        "tool_input",
        "command_output",
        "transcript_path",
    ] {
        assert!(
            !persisted.contains(forbidden),
            "persisted spool record leaked `{forbidden}`: {persisted}"
        );
    }

    let duplicate = write_record(&paths, &record)?;
    assert_eq!(duplicate, SpoolWriteOutcome::Duplicate(path));

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn claude_hook_maps_all_five_kinds_and_rejects_unsupported_without_leaking_payload()
-> Result<(), Box<dyn Error>> {
    let ctx = ClaudeHookContext {
        event_id: None,
        session: None,
        terminal_id: None,
        attempt: non_zero(2)?,
        now: Timestamp::parse("2026-12-23T10:05:00Z")?,
    };

    let cases = [
        (
            r#"{"hook_event_name":"SessionStart","session_id":"s1"}"#,
            SessionEventKind::Start,
            SafeErrorClass::None,
        ),
        (
            r#"{"hook_event_name":"PermissionRequest","session_id":"s1","tool_input":{"cmd":"rm -rf /"}}"#,
            SessionEventKind::PermissionWait,
            SafeErrorClass::None,
        ),
        (
            r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","session_id":"s1","message":"SECRET"}"#,
            SessionEventKind::PermissionWait,
            SafeErrorClass::None,
        ),
        (
            r#"{"hook_event_name":"PostToolUseFailure","session_id":"s1","error":"permission denied"}"#,
            SessionEventKind::ToolFailure,
            SafeErrorClass::PermissionDenied,
        ),
        (
            r#"{"hook_event_name":"StopFailure","session_id":"s1","error_type":"rate_limit"}"#,
            SessionEventKind::ApiError,
            SafeErrorClass::RateLimit,
        ),
        (
            r#"{"hook_event_name":"Stop","session_id":"s1","last_assistant_message":"SECRET_REPLY"}"#,
            SessionEventKind::Stop,
            SafeErrorClass::None,
        ),
    ];

    for (payload, expected_kind, expected_err) in cases {
        let HookParseOutcome::Record(rec) = parse_claude_hook_bytes(payload.as_bytes(), &ctx)?
        else {
            return Err("expected record".into());
        };
        assert_eq!(rec.kind(), expected_kind);
        assert_eq!(rec.error_class(), expected_err);
        assert_eq!(rec.attempt().get(), 2);
    }

    let ignored = parse_claude_hook_bytes(
        br#"{"hook_event_name":"Notification","notification_type":"idle_prompt","session_id":"s1"}"#,
        &ctx,
    )?;
    assert!(matches!(ignored, HookParseOutcome::Ignored { .. }));

    let secret_unknown = br#"{"hook_event_name":"SECRET_EVENT_NAME","session_id":"s1"}"#;
    let err = parse_claude_hook_bytes(secret_unknown, &ctx)
        .err()
        .ok_or("expected unsupported hook error")?;
    assert!(!err.to_string().contains("SECRET_EVENT_NAME"));

    assert!(parse_local_record_bytes(
        br#"{"schema_version":1,"event_id":"e1","source":"claude_code","session":"s1","attempt":1,"timestamp":"2026-12-23T10:00:00Z","kind":"start","error_class":"none","prompt":"leak"}"#
    ).is_err());

    Ok(())
}

#[test]
fn spool_isolates_malformed_oversized_symlinks_and_stale_temps() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("spool-isolation")?;
    let paths = StatePaths::new(&root, RunMode::Live);

    assert!(read_spool(&paths)?.is_empty());

    let valid = SessionEventRecord::new(SessionEventRecordInput {
        schema_version: SESSION_EVENT_SCHEMA_VERSION,
        event_id: NativeEventId::parse("evt-good")?,
        source: SessionEventSource::ClaudeCode,
        session: SessionId::parse("s1")?,
        terminal_id: Some(HerdrId::parse("term-1")?),
        attempt: non_zero(1)?,
        timestamp: Timestamp::parse("2026-12-23T10:00:00Z")?,
        kind: SessionEventKind::Start,
        error_class: SafeErrorClass::None,
        token_usage: None,
    })?;
    write_record(&paths, &valid)?;

    let conflicting = SessionEventRecord::new(SessionEventRecordInput {
        schema_version: SESSION_EVENT_SCHEMA_VERSION,
        event_id: NativeEventId::parse("evt-good")?,
        source: SessionEventSource::ClaudeCode,
        session: SessionId::parse("s1")?,
        terminal_id: Some(HerdrId::parse("term-1")?),
        attempt: non_zero(1)?,
        timestamp: Timestamp::parse("2026-12-23T10:00:01Z")?,
        kind: SessionEventKind::Stop,
        error_class: SafeErrorClass::None,
        token_usage: None,
    })?;
    assert!(write_record(&paths, &conflicting).is_err());

    let spool_dir = paths.session_events_dir();
    fs::write(spool_dir.join("00-bad.json"), b"{not valid json")?;
    fs::write(spool_dir.join("01-huge.json"), vec![b'a'; 4096])?;
    fs::write(spool_dir.join(".event.tmp.99999.0"), b"partial crash")?;
    let outside = root.join("outside.json");
    fs::write(&outside, serde_json::to_vec(&valid)?)?;
    symlink(&outside, spool_dir.join("02-link.json"))?;

    let entries = read_spool(&paths)?;
    assert_eq!(entries.len(), 4);
    let valid_count = entries
        .iter()
        .filter(|e| matches!(e.content, SpoolContent::Valid(_)))
        .count();
    let malformed_count = entries
        .iter()
        .filter(|e| matches!(e.content, SpoolContent::Malformed { .. }))
        .count();
    assert_eq!(valid_count, 1);
    assert_eq!(malformed_count, 3);

    // read_spool must be strictly read-only
    assert!(spool_dir.join(".event.tmp.99999.0").exists());
    assert!(spool_dir.join("evt-good.json").exists());

    let consumed: Vec<PathBuf> = entries.into_iter().map(|e| e.path).collect();
    acknowledge_spool(&paths, &consumed)?;
    assert!(read_spool(&paths)?.is_empty());
    assert!(!spool_dir.join(".event.tmp.99999.0").exists());
    assert!(
        outside.exists(),
        "unlinking symlink must preserve external target"
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn retention_enforces_bounds_and_advances_watermark() -> Result<(), Box<dyn Error>> {
    let mut state = SessionEventState::empty();
    let config = SessionEventConfig {
        enabled: true,
        max_retained_events: 2,
        max_seen_ids: 3,
        max_sessions: 2,
        max_age_secs: 3600,
    };
    config.validate()?;

    let now = Timestamp::parse("2026-12-23T12:00:00Z")?;
    let timestamps = [
        ("e1", "s1", "2026-12-23T10:00:00Z"), // older than max_age_secs (7200s > 3600s)
        ("e2", "s2", "2026-12-23T11:30:00Z"),
        ("e3", "s3", "2026-12-23T11:40:00Z"),
        ("e4", "s4", "2026-12-23T11:50:00Z"),
        ("e5", "s5", "2026-12-23T11:55:00Z"),
    ];

    for (id, sess, ts) in timestamps {
        let ts = Timestamp::parse(ts)?;
        let eid = NativeEventId::parse(id)?;
        let sid = SessionId::parse(sess)?;
        state.seen_ids.insert(eid.clone(), ts.clone());
        state.recent_events.push(StoredSessionEvent {
            event_id: eid.clone(),
            source: SessionEventSource::ClaudeCode,
            session: sid.clone(),
            terminal_id: None,
            attempt: non_zero(1)?,
            timestamp: ts.clone(),
            ingested_at: now.clone(),
            kind: SessionEventKind::Start,
            error_class: SafeErrorClass::None,
            reconciliation: ReconciliationStatus::Observed,
            herdr_status: None,
            token_usage: None,
        });
        state.sessions.insert(
            sid.clone(),
            SessionObservation {
                session: sid,
                source: SessionEventSource::ClaudeCode,
                terminal_id: None,
                work_id: None,
                provider_pool: None,
                current_attempt: non_zero(1)?,
                last_event_id: eid,
                last_kind: SessionEventKind::Start,
                last_error_class: SafeErrorClass::None,
                last_event_at: ts,
                last_ingested_at: now.clone(),
                herdr_status: None,
                reconciliation: ReconciliationStatus::Observed,
                stop_observed: false,
                permission_wait_observed: false,
                authoritative_pr_present: None,
                starts: 1,
                permission_waits: 0,
                tool_failures: 0,
                api_errors: 0,
                stops: 0,
                reported_token_usage: None,
            },
        );
    }

    let evicted = state.enforce_retention(&now, config);
    assert!(evicted > 0);
    assert_eq!(state.seen_ids.len(), 3);
    assert_eq!(state.recent_events.len(), 2);
    assert_eq!(state.sessions.len(), 2);
    assert_eq!(
        state.retention_watermark,
        Some(Timestamp::parse("2026-12-23T11:30:00Z")?)
    );
    assert!(state.seen_ids.contains_key(&NativeEventId::parse("e3")?));
    assert!(state.seen_ids.contains_key(&NativeEventId::parse("e4")?));
    assert!(state.seen_ids.contains_key(&NativeEventId::parse("e5")?));
    let recent_ids: Vec<&str> = state
        .recent_events
        .iter()
        .map(|event| event.event_id.as_str())
        .collect();
    assert_eq!(recent_ids, vec!["e4", "e5"]);
    Ok(())
}

#[test]
fn claude_hook_extracts_valid_token_usage_and_leaves_absent_or_partial_usage_unknown()
-> Result<(), Box<dyn Error>> {
    let ctx = ClaudeHookContext {
        event_id: None,
        session: None,
        terminal_id: None,
        attempt: non_zero(1)?,
        now: Timestamp::parse("2026-12-23T10:00:00Z")?,
    };
    let with_usage = br#"{
        "hook_event_name": "Stop",
        "session_id": "sess-usage",
        "usage": {
            "input_tokens": 2500,
            "output_tokens": 750,
            "cache_read_input_tokens": 1000,
            "prompt": "must be ignored"
        }
    }"#;
    let HookParseOutcome::Record(record) = parse_claude_hook_bytes(with_usage, &ctx)? else {
        return Err("expected record".into());
    };
    let usage = record.token_usage().ok_or("expected reported usage")?;
    assert_eq!(usage.input_tokens, 2500);
    assert_eq!(usage.output_tokens, 750);
    assert_eq!(usage.cache_read_tokens, Some(1000));
    assert_eq!(usage.effective_total_tokens(), 4250);

    let partial_usage = br#"{
        "hook_event_name": "Stop",
        "session_id": "sess-partial",
        "usage": { "input_tokens": 2500 }
    }"#;
    let HookParseOutcome::Record(partial_record) = parse_claude_hook_bytes(partial_usage, &ctx)?
    else {
        return Err("expected record".into());
    };
    assert_eq!(partial_record.token_usage(), None);

    let no_usage = br#"{"hook_event_name": "Stop", "session_id": "sess-none"}"#;
    let HookParseOutcome::Record(no_usage_record) = parse_claude_hook_bytes(no_usage, &ctx)? else {
        return Err("expected record".into());
    };
    assert_eq!(no_usage_record.token_usage(), None);
    Ok(())
}
