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
        format_log_unavailable_diagnostic("gh rejected operation: HTTP 500: Internal Server Error"),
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
        format_log_unavailable_diagnostic("bkt execution failed: TimedOut { timeout_ms: 30000 }"),
        "view_failed_check_logs: unavailable"
    );
}
