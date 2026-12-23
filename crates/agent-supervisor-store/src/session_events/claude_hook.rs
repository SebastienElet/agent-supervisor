use std::{fmt::Write as _, num::NonZeroU32};

use serde_json::{Map, Value};

use agent_supervisor_domain::{
    HerdrId, MAX_SESSION_EVENT_BYTES, NativeEventId, ReportedTokenUsage,
    SESSION_EVENT_SCHEMA_VERSION, SafeErrorClass, SessionEventKind, SessionEventRecord,
    SessionEventRecordInput, SessionEventSource, SessionId, Timestamp, sha256,
};

use crate::store::StoreError;

pub const MAX_HOOK_INPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ClaudeHookContext {
    pub event_id: Option<NativeEventId>,
    pub session: Option<SessionId>,
    pub terminal_id: Option<HerdrId>,
    pub attempt: NonZeroU32,
    pub now: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookParseOutcome {
    Record(SessionEventRecord),
    Ignored { reason: &'static str },
}

/// Parses and redacts an untrusted Claude Code hook JSON payload.
///
/// Prompts, raw tool arguments, command output, file paths, transcript paths, and free-form error
/// text are discarded before persistence.
///
/// # Errors
/// Returns [`StoreError`] if the payload exceeds 64 KiB, is not a valid JSON object, lacks
/// required identifiers, or names an unsupported hook event.
pub fn parse_claude_hook_bytes(
    raw: &[u8],
    ctx: &ClaudeHookContext,
) -> Result<HookParseOutcome, StoreError> {
    if raw.len() > MAX_HOOK_INPUT_BYTES {
        return Err(StoreError::InvalidField {
            field: "hook_payload",
            reason: "Claude Code hook input exceeds 64 KiB bound",
        });
    }
    let value: Value = serde_json::from_slice(raw).map_err(|_| StoreError::InvalidField {
        field: "hook_payload",
        reason: "Claude Code hook input must be valid JSON",
    })?;
    let Some(object) = value.as_object() else {
        return Err(StoreError::InvalidField {
            field: "hook_payload",
            reason: "Claude Code hook input must be a JSON object",
        });
    };

    let hook_event_name = object
        .get("hook_event_name")
        .and_then(Value::as_str)
        .ok_or(StoreError::InvalidField {
            field: "hook_event_name",
            reason: "missing string `hook_event_name`",
        })?;

    let Some((kind, error_class)) = map_hook_event(hook_event_name, object)? else {
        return Ok(HookParseOutcome::Ignored {
            reason: "non-permission notification ignored",
        });
    };

    let session = extract_session(object, ctx)?;
    let terminal_id = extract_terminal_id(object, ctx)?;
    let attempt = extract_attempt(object, ctx)?;
    let timestamp = extract_timestamp(object, ctx)?;
    let event_id = extract_event_id(
        object,
        ctx,
        &session,
        terminal_id.as_ref(),
        attempt,
        &timestamp,
        kind,
        error_class,
        hook_event_name,
    )?;

    let token_usage = extract_token_usage(object);
    let record = SessionEventRecord::new(SessionEventRecordInput {
        schema_version: SESSION_EVENT_SCHEMA_VERSION,
        event_id,
        source: SessionEventSource::ClaudeCode,
        session,
        terminal_id,
        attempt,
        timestamp,
        kind,
        error_class,
        token_usage,
    })
    .map_err(|_| StoreError::InvalidCombination {
        reason: "normalized Claude Code hook record failed validation",
    })?;

    Ok(HookParseOutcome::Record(record))
}

/// Strictly parses a direct bounded local [`SessionEventRecord`] JSON payload (`deny_unknown_fields`).
///
/// # Errors
/// Returns [`StoreError`] if the payload exceeds 2048 bytes or fails strict schema validation.
pub fn parse_local_record_bytes(raw: &[u8]) -> Result<SessionEventRecord, StoreError> {
    if raw.len() > MAX_SESSION_EVENT_BYTES {
        return Err(StoreError::InvalidField {
            field: "session_event",
            reason: "local session event record exceeds 2048-byte bound",
        });
    }
    serde_json::from_slice(raw).map_err(|_| StoreError::InvalidField {
        field: "session_event",
        reason: "local session event record failed strict schema validation",
    })
}

fn map_hook_event(
    hook_event_name: &str,
    object: &Map<String, Value>,
) -> Result<Option<(SessionEventKind, SafeErrorClass)>, StoreError> {
    match hook_event_name {
        "SessionStart" => Ok(Some((SessionEventKind::Start, SafeErrorClass::None))),
        "PermissionRequest" => Ok(Some((
            SessionEventKind::PermissionWait,
            SafeErrorClass::None,
        ))),
        "Notification" => {
            let notification_type = object
                .get("notification_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            if notification_type == "permission_prompt" {
                Ok(Some((
                    SessionEventKind::PermissionWait,
                    SafeErrorClass::None,
                )))
            } else {
                Ok(None)
            }
        }
        "PostToolUseFailure" => Ok(Some((
            SessionEventKind::ToolFailure,
            classify_tool_failure(object),
        ))),
        "StopFailure" => Ok(Some((
            SessionEventKind::ApiError,
            classify_api_error(object),
        ))),
        "Stop" => Ok(Some((SessionEventKind::Stop, SafeErrorClass::None))),
        _ => Err(StoreError::InvalidField {
            field: "hook_event_name",
            reason: "unsupported Claude Code hook event",
        }),
    }
}

fn extract_session(
    object: &Map<String, Value>,
    ctx: &ClaudeHookContext,
) -> Result<SessionId, StoreError> {
    if let Some(session) = &ctx.session {
        return Ok(session.clone());
    }
    let raw_session = object
        .get("session_id")
        .or_else(|| object.get("session"))
        .and_then(Value::as_str)
        .ok_or(StoreError::InvalidField {
            field: "session_id",
            reason: "missing string `session_id`",
        })?;
    SessionId::parse(raw_session).map_err(|_| StoreError::InvalidField {
        field: "session_id",
        reason: "invalid session identifier",
    })
}

fn extract_terminal_id(
    object: &Map<String, Value>,
    ctx: &ClaudeHookContext,
) -> Result<Option<HerdrId>, StoreError> {
    if let Some(terminal_id) = &ctx.terminal_id {
        return Ok(Some(terminal_id.clone()));
    }
    match object.get("terminal_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw_terminal)) => {
            HerdrId::parse(raw_terminal)
                .map(Some)
                .map_err(|_| StoreError::InvalidField {
                    field: "terminal_id",
                    reason: "invalid Herdr terminal identifier",
                })
        }
        Some(_) => Err(StoreError::InvalidField {
            field: "terminal_id",
            reason: "terminal_id must be a string",
        }),
    }
}

fn extract_attempt(
    object: &Map<String, Value>,
    ctx: &ClaudeHookContext,
) -> Result<NonZeroU32, StoreError> {
    match object.get("attempt") {
        None | Some(Value::Null) => Ok(ctx.attempt),
        Some(value) => value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .and_then(NonZeroU32::new)
            .ok_or(StoreError::InvalidField {
                field: "attempt",
                reason: "attempt must be a positive integer",
            }),
    }
}

fn extract_token_usage(object: &Map<String, Value>) -> Option<ReportedTokenUsage> {
    let usage = object
        .get("token_usage")
        .or_else(|| object.get("usage"))
        .and_then(Value::as_object)?;
    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64)?;
    let output_tokens = usage.get("output_tokens").and_then(Value::as_u64)?;
    let cache_read_tokens = usage
        .get("cache_read_tokens")
        .or_else(|| usage.get("cache_read_input_tokens"))
        .and_then(Value::as_u64);
    let cache_write_tokens = usage
        .get("cache_write_tokens")
        .or_else(|| usage.get("cache_creation_input_tokens"))
        .and_then(Value::as_u64);
    let total_tokens = usage.get("total_tokens").and_then(Value::as_u64);
    let candidate = ReportedTokenUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        total_tokens,
    };
    candidate.validate().ok().map(|()| candidate)
}

fn extract_timestamp(
    object: &Map<String, Value>,
    ctx: &ClaudeHookContext,
) -> Result<Timestamp, StoreError> {
    match object.get("timestamp") {
        None | Some(Value::Null) => Ok(ctx.now.clone()),
        Some(Value::String(raw_ts)) => {
            Timestamp::parse(raw_ts).map_err(|_| StoreError::InvalidField {
                field: "timestamp",
                reason: "invalid UTC RFC 3339 timestamp",
            })
        }
        Some(_) => Err(StoreError::InvalidField {
            field: "timestamp",
            reason: "timestamp must be a string",
        }),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "deterministic event identity hashes all canonical envelope fields"
)]
fn extract_event_id(
    object: &Map<String, Value>,
    ctx: &ClaudeHookContext,
    session: &SessionId,
    terminal_id: Option<&HerdrId>,
    attempt: NonZeroU32,
    timestamp: &Timestamp,
    kind: SessionEventKind,
    error_class: SafeErrorClass,
    hook_event_name: &str,
) -> Result<NativeEventId, StoreError> {
    if let Some(id) = &ctx.event_id {
        return Ok(id.clone());
    }
    match object.get("event_id") {
        Some(Value::String(raw_id)) => {
            NativeEventId::parse(raw_id).map_err(|_| StoreError::InvalidField {
                field: "event_id",
                reason: "invalid event identifier",
            })
        }
        None | Some(Value::Null) => {
            let tool_use_id = object.get("tool_use_id").and_then(Value::as_str);
            derive_event_id(
                SessionEventSource::ClaudeCode,
                session,
                terminal_id,
                attempt,
                timestamp,
                kind,
                error_class,
                hook_event_name,
                tool_use_id,
            )
        }
        Some(_) => Err(StoreError::InvalidField {
            field: "event_id",
            reason: "event_id must be a string",
        }),
    }
}

fn classify_api_error(object: &Map<String, Value>) -> SafeErrorClass {
    let raw = object
        .get("error_class")
        .or_else(|| object.get("error_type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match raw.trim().to_ascii_lowercase().as_str() {
        "rate_limit" | "rate_limit_error" | "429" => SafeErrorClass::RateLimit,
        "authentication_failed"
        | "authentication_error"
        | "oauth_org_not_allowed"
        | "cloud_credential_error" => SafeErrorClass::AuthenticationFailed,
        "billing_error" | "account_on_hold" => SafeErrorClass::BillingError,
        "server_error" | "provider_outage" | "overloaded" | "overloaded_error" | "503" | "502" => {
            SafeErrorClass::ProviderOutage
        }
        "invalid_request" | "invalid_request_error" => SafeErrorClass::InvalidRequest,
        "model_not_found" => SafeErrorClass::ModelNotFound,
        "max_output_tokens" | "context_limit" | "context_length_exceeded" => {
            SafeErrorClass::ContextLimit
        }
        "timeout" | "request_timeout" => SafeErrorClass::Timeout,
        "network_error" | "connection_error" => SafeErrorClass::NetworkError,
        _ => SafeErrorClass::Unknown,
    }
}

fn classify_tool_failure(object: &Map<String, Value>) -> SafeErrorClass {
    if let Some(raw_type) = object
        .get("error_class")
        .or_else(|| object.get("error_type"))
        .and_then(Value::as_str)
    {
        match raw_type.trim().to_ascii_lowercase().as_str() {
            "permission_denied" | "eacces" | "eperm" => return SafeErrorClass::PermissionDenied,
            "timeout" | "timed_out" | "etimedout" => return SafeErrorClass::Timeout,
            "network_error" | "connection_refused" | "connection_reset" => {
                return SafeErrorClass::NetworkError;
            }
            "rate_limit" => return SafeErrorClass::RateLimit,
            "provider_outage" | "server_error" => return SafeErrorClass::ProviderOutage,
            "tool_execution_failed" => return SafeErrorClass::ToolExecutionFailed,
            "unknown" => return SafeErrorClass::Unknown,
            _ => {}
        }
    }

    if let Some(raw_error) = object.get("error").and_then(Value::as_str) {
        let lower = raw_error
            .chars()
            .take(512)
            .collect::<String>()
            .to_ascii_lowercase();
        if lower.contains("permission denied") || lower.contains("operation not permitted") {
            return SafeErrorClass::PermissionDenied;
        }
        if lower.contains("timed out") || lower.contains("timeout") {
            return SafeErrorClass::Timeout;
        }
        if lower.contains("connection refused")
            || lower.contains("connection reset")
            || lower.contains("network")
        {
            return SafeErrorClass::NetworkError;
        }
        if lower.contains("rate limit") || lower.contains("429") {
            return SafeErrorClass::RateLimit;
        }
    }

    SafeErrorClass::ToolExecutionFailed
}

#[expect(
    clippy::too_many_arguments,
    reason = "deterministic event identity hashes all canonical envelope fields"
)]
fn derive_event_id(
    source: SessionEventSource,
    session: &SessionId,
    terminal_id: Option<&HerdrId>,
    attempt: NonZeroU32,
    timestamp: &Timestamp,
    kind: SessionEventKind,
    error_class: SafeErrorClass,
    hook_event_name: &str,
    tool_use_id: Option<&str>,
) -> Result<NativeEventId, StoreError> {
    let mut input = Vec::new();
    input.extend_from_slice(source.as_str().as_bytes());
    input.push(0);
    input.extend_from_slice(session.as_str().as_bytes());
    input.push(0);
    if let Some(tid) = terminal_id {
        input.extend_from_slice(tid.as_str().as_bytes());
    }
    input.push(0);
    input.extend_from_slice(&attempt.get().to_be_bytes());
    input.push(0);
    input.extend_from_slice(timestamp.as_str().as_bytes());
    input.push(0);
    input.extend_from_slice(kind.as_str().as_bytes());
    input.push(0);
    input.extend_from_slice(error_class.as_str().as_bytes());
    input.push(0);
    input.extend_from_slice(hook_event_name.as_bytes());
    input.push(0);
    if let Some(tool_use_id) = tool_use_id {
        input.extend_from_slice(tool_use_id.as_bytes());
    }
    let digest = sha256(&input);
    let mut id = String::from("claude-");
    for byte in digest.iter().take(16) {
        let _ = write!(id, "{byte:02x}");
    }
    NativeEventId::parse(id).map_err(|_| StoreError::InvalidField {
        field: "event_id",
        reason: "failed to format derived event_id",
    })
}
