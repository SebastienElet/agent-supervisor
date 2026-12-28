use agent_supervisor_domain::{
    ErrorCode, NonEmptyText, PartialError, PartialErrorScope, PullRequest,
};
use agent_supervisor_forge::dispatch::{CheckRunEvidence, DispatchForgePort};
use agent_supervisor_store::store::{DecisionRecord, MachineState};

use super::ci::{FailureClass, classify_failure, decision_pull_request};
use crate::run::RunError;

const LOG_OPERATION: &str = "view_failed_check_logs";
const LOG_UNAVAILABLE_CODE: &str = "ci_log_unavailable";

pub(super) struct CheckClassification {
    pub class: FailureClass,
    pub log_diagnostic: Option<String>,
    pub newly_recorded: bool,
}

pub(super) fn classify_check_run(
    forge: &dyn DispatchForgePort,
    pr: &PullRequest,
    check_id: &str,
    check: &CheckRunEvidence,
    cached_diagnostic: Option<&str>,
) -> CheckClassification {
    let class = classify_failure(&check.evidence);
    if class != FailureClass::Unknown {
        return CheckClassification {
            class,
            log_diagnostic: None,
            newly_recorded: false,
        };
    }
    if let Some(diagnostic) = cached_diagnostic {
        return CheckClassification {
            class: FailureClass::Unknown,
            log_diagnostic: Some(diagnostic.to_owned()),
            newly_recorded: false,
        };
    }
    match forge.view_failed_check_logs(pr.repository(), check_id, check.details_url.as_deref()) {
        Ok(Some(logs)) => CheckClassification {
            class: classify_failure(&logs),
            log_diagnostic: None,
            newly_recorded: false,
        },
        Ok(None) => CheckClassification {
            class: FailureClass::Unknown,
            log_diagnostic: None,
            newly_recorded: false,
        },
        Err(raw_error) => CheckClassification {
            class: FailureClass::Unknown,
            log_diagnostic: Some(format_log_unavailable_diagnostic(&raw_error)),
            newly_recorded: true,
        },
    }
}

pub(super) fn check_fingerprint(pr: &PullRequest, head_sha: &str, check_id: &str) -> String {
    format!("{}:{head_sha}:{check_id}", pr.key())
}

pub(super) fn format_log_unavailable_diagnostic(raw_error: &str) -> String {
    extract_http_status(raw_error).map_or_else(
        || format!("{LOG_OPERATION}: unavailable"),
        |status| format!("{LOG_OPERATION}: HTTP {status}"),
    )
}

pub(super) fn log_unavailable_partial_error(
    state: &MachineState,
    decision: &DecisionRecord,
    diagnostic: &str,
) -> Result<Option<PartialError>, RunError> {
    let Some(pr) = decision_pull_request(decision, state) else {
        return Ok(None);
    };
    let code = ErrorCode::parse(LOG_UNAVAILABLE_CODE).map_err(RunError::Validation)?;
    let message = NonEmptyText::parse(diagnostic).map_err(RunError::Validation)?;
    Ok(Some(PartialError::new(
        PartialErrorScope::PullRequest {
            forge: pr.forge(),
            repository: pr.repository().clone(),
            number: pr.number(),
        },
        Some(code),
        message,
    )))
}

pub(in crate::run) fn collect_new_log_partial_errors(
    previous: &MachineState,
    current: &MachineState,
    decision: &DecisionRecord,
    out: &mut Vec<PartialError>,
) -> Result<(), RunError> {
    for (fingerprint, diagnostic) in &current.planning().ci_log_diagnostics {
        if previous.planning().ci_log_diagnostics.get(fingerprint) == Some(diagnostic) {
            continue;
        }
        if let Some(partial) = log_unavailable_partial_error(current, decision, diagnostic)?
            && !out.contains(&partial)
        {
            out.push(partial);
        }
    }
    Ok(())
}

fn extract_http_status(raw: &str) -> Option<u16> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || looks_like_http_header(trimmed) {
            continue;
        }
        if let Some(code) = extract_status_from_line(trimmed) {
            return Some(code);
        }
    }
    None
}

fn looks_like_http_header(line: &str) -> bool {
    let Some((name, _)) = line.split_once(':') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !name.eq_ignore_ascii_case("error")
        && !name.eq_ignore_ascii_case("http")
        && !name.eq_ignore_ascii_case("status")
}

fn extract_status_from_line(line: &str) -> Option<u16> {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for (idx, _) in lower.char_indices() {
        let prev_is_word = idx
            .checked_sub(1)
            .and_then(|pos| bytes.get(pos))
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
        if prev_is_word {
            continue;
        }
        let Some(rest) = lower.get(idx..) else {
            continue;
        };
        let candidate = rest
            .strip_prefix("http")
            .and_then(strip_http_version_and_sep)
            .or_else(|| {
                rest.strip_prefix("status")
                    .and_then(strip_status_label_and_sep)
            })
            .or_else(|| {
                rest.strip_prefix("error")
                    .and_then(strip_error_label_and_sep)
            });
        if let Some(code) = candidate.and_then(parse_http_error_code) {
            return Some(code);
        }
    }
    None
}

fn strip_http_version_and_sep(rest: &str) -> Option<&str> {
    let after_version = rest
        .strip_prefix("/1.0")
        .or_else(|| rest.strip_prefix("/1.1"))
        .or_else(|| rest.strip_prefix("/2.0"))
        .or_else(|| rest.strip_prefix("/2"))
        .or_else(|| rest.strip_prefix("/3"))
        .unwrap_or(rest);
    strip_separator(after_version)
}

fn strip_status_label_and_sep(rest: &str) -> Option<&str> {
    let after_label = rest
        .strip_prefix("_code")
        .or_else(|| rest.strip_prefix(" code"))
        .unwrap_or(rest);
    strip_separator(after_label)
}

fn strip_error_label_and_sep(rest: &str) -> Option<&str> {
    let after_colon = rest.strip_prefix(':').unwrap_or(rest);
    if after_colon.len() == rest.len() && !rest.starts_with(' ') {
        return None;
    }
    Some(after_colon.trim_start())
}

fn strip_separator(rest: &str) -> Option<&str> {
    let first = rest.as_bytes().first()?;
    if !matches!(first, b' ' | b':' | b'=' | b'_') {
        return None;
    }
    Some(rest.trim_start_matches([' ', ':', '=', '_']))
}

fn parse_http_error_code(rest: &str) -> Option<u16> {
    let digits = rest.get(..3)?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if rest.as_bytes().get(3).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let code: u16 = digits.parse().ok()?;
    (400..=599).contains(&code).then_some(code)
}

#[cfg(test)]
mod tests {
    use super::format_log_unavailable_diagnostic;

    #[test]
    fn extracts_http_status_without_leaking_headers_credentials_or_logs() {
        assert_eq!(
            format_log_unavailable_diagnostic(
                "bkt rejected operation: Error: 406 Not Acceptable\nAuthorization: Bearer secret-token\nAccept: application/json\nraw log output"
            ),
            "view_failed_check_logs: HTTP 406"
        );
        assert_eq!(
            format_log_unavailable_diagnostic(
                "gh rejected operation: HTTP 500: Internal Server Error"
            ),
            "view_failed_check_logs: HTTP 500"
        );
        assert_eq!(
            format_log_unavailable_diagnostic("bkt rejected operation: HTTP/1.1 403 Forbidden"),
            "view_failed_check_logs: HTTP 403"
        );
        assert_eq!(
            format_log_unavailable_diagnostic("bkt rejected operation: status_code=429"),
            "view_failed_check_logs: HTTP 429"
        );
        assert_eq!(
            format_log_unavailable_diagnostic(
                "Authorization: Bearer error 500\nAccept: application/json\nraw log: 406 bytes"
            ),
            "view_failed_check_logs: unavailable"
        );
        assert_eq!(
            format_log_unavailable_diagnostic(
                "bkt execution failed: TimedOut { timeout_ms: 30000 }"
            ),
            "view_failed_check_logs: unavailable"
        );
    }
}
