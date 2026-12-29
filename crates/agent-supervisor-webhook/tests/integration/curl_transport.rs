use std::{fs, path::Path, time::Duration};

use agent_supervisor_webhook::{
    CurlWebhookTransport, WebhookError, WebhookRequest, WebhookSecret, WebhookTransport, WebhookUrl,
};

use crate::{
    support::write_executable,
    webhook_support::{LocalWebhookServer, TempDir, TestResult},
};

#[test]
fn curl_sends_bearer_authorization_over_exact_json_bytes() -> TestResult {
    let tmp = TempDir::new("curl-bearer")?;
    let binary = tmp.path().join("curl-probe");
    write_executable(
        &binary,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$0.args"
previous=
for arg in "$@"; do
    if [ "$previous" = --config ]; then
        printf '%s' "$arg" > "$0.config-path"
        cp -p "$arg" "$0.config"
        break
    fi
    previous=$arg
done
exec curl "$@"
"#,
    )?;
    let server = LocalWebhookServer::start_static("HTTP/1.1 200 OK", "{}")?;
    let secret = WebhookSecret::parse("unit-test-\"quoted\"-key\\with\\backslashes")?;
    let body = "{\n  \"message\": \"Héllo, webhook!\"\n}\n"
        .as_bytes()
        .to_vec();
    let request = WebhookRequest {
        url: WebhookUrl::parse(server.url("/hook"))?,
        secret,
        body: body.clone(),
    };

    assert!(!format!("{request:?}").contains("unit-test-\"quoted\"-key\\with\\backslashes"));
    let response =
        CurlWebhookTransport::with_binary(&binary, Duration::from_secs(5))?.send(&request)?;
    assert!(response.is_accepted());
    let args = fs::read_to_string(binary.with_extension("args"))?;
    assert!(!args.contains("unit-test-\"quoted\"-key\\with\\backslashes"));
    assert!(!args.contains("Authorization"));
    assert!(!args.contains("X-Hub-Signature-256"));
    let config_path = fs::read_to_string(binary.with_extension("config-path"))?;
    assert!(!Path::new(&config_path).exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(binary.with_extension("config"))?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let received = requests.first().ok_or("expected one HTTP request")?;
    assert_eq!(received.method, "POST");
    assert_eq!(received.target, "/hook");
    assert_eq!(received.body, body);
    assert_eq!(
        received.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        received.headers.get("authorization").map(String::as_str),
        Some("Bearer unit-test-\"quoted\"-key\\with\\backslashes")
    );
    for forbidden in [
        "x-hub-signature-256",
        "x-supervisor-signature",
        "x-supervisor-timestamp",
        "x-supervisor-delivery-id",
    ] {
        assert!(!received.headers.contains_key(forbidden));
    }
    for header in ["authorization", "content-type"] {
        assert_eq!(
            received
                .raw_headers
                .lines()
                .filter(|line| {
                    line.split_once(':')
                        .is_some_and(|(name, _)| name.eq_ignore_ascii_case(header))
                })
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn curl_failure_redacts_bearer_secret_and_removes_private_config() -> TestResult {
    let tmp = TempDir::new("curl-bearer-error")?;
    let binary = tmp.path().join("curl-error");
    write_executable(
        &binary,
        r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    if [ "$1" = --config ]; then
        shift
        printf '%s' "$1" > "$0.config-path"
        cat "$1" >&2
        break
    fi
    shift
done
cat > /dev/null
exit 7
"#,
    )?;
    let secret_raw = "unit-test-transport-secret";
    let request = WebhookRequest {
        url: WebhookUrl::parse("http://127.0.0.1/hook")?,
        secret: WebhookSecret::parse(secret_raw)?,
        body: b"{}".to_vec(),
    };
    let transport = CurlWebhookTransport::with_binary(&binary, Duration::from_secs(5))?;
    let Err(WebhookError::Transport { exit_code, detail }) = transport.send(&request) else {
        return Err("expected curl transport error".into());
    };
    assert_eq!(exit_code, Some(7));
    assert!(!detail.contains(secret_raw));
    assert!(detail.contains("Bearer [REDACTED]"));
    let config_path = fs::read_to_string(binary.with_extension("config-path"))?;
    assert!(!Path::new(&config_path).exists());
    Ok(())
}
