use super::*;

fn assert_minimal_payload_keys(
    body_text: &str,
    expected_id: &DecisionId,
) -> Result<(), Box<dyn Error>> {
    let json: serde_json::Value = serde_json::from_str(body_text)?;
    let root = json.as_object().ok_or("expected JSON object")?;
    let mut root_keys: Vec<&str> = root.keys().map(String::as_str).collect();
    root_keys.sort_unstable();
    assert_eq!(
        root_keys,
        vec![
            "decision_count",
            "decisions",
            "delivery_id",
            "evaluated_at",
            "recommended_agent",
            "schema_version",
        ]
    );

    let dec = root
        .get("decisions")
        .and_then(serde_json::Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(serde_json::Value::as_object)
        .ok_or("expected first decision object")?;
    let mut dec_keys: Vec<&str> = dec.keys().map(String::as_str).collect();
    dec_keys.sort_unstable();
    assert_eq!(
        dec_keys,
        vec!["attempt", "created_at", "event_count", "id", "kind"]
    );
    assert_eq!(
        dec.get("id").and_then(serde_json::Value::as_str),
        Some(expected_id.as_str())
    );
    assert_eq!(
        dec.get("event_count").and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert_eq!(
        dec.get("attempt").and_then(serde_json::Value::as_u64),
        Some(1)
    );
    Ok(())
}

#[test]
fn webhook_payload_contains_only_minimal_metadata_and_no_code_pro_data_or_secrets()
-> Result<(), Box<dyn Error>> {
    let secret_raw = ephemeral_test_key("minimal-meta");
    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;

    let t0 = ts("2026-12-15T14:00:00Z")?;
    let pro_event: agent_supervisor_domain::EventId =
        "bitbucket:acme-corp/confidential-payroll#99:comment=comment-secret-999".parse()?;
    let decision_id = DecisionId::parse("pr_comment-abcdef0123456789abcdef0123456789")?;
    let record = DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse(KIND_PR_COMMENT)?,
        vec![pro_event],
        NonEmptyText::parse(
            "Fix Acme Corp confidential payroll formula in src/payroll.rs line 42",
        )?,
        t0.clone(),
    )?;

    let batch = WakeupBatch {
        evaluated_at: t0,
        route: agent_supervisor_process::route::RouteDecision {
            agent: Agent::Grok,
            provider: Some(Provider::Cursor),
            command: Some(vec![
                "cursor-agent".to_owned(),
                "--model".to_owned(),
                "grok-4.7".to_owned(),
            ]),
            evaluations: vec![agent_supervisor_process::route::CandidateEvaluation {
                agent: Agent::Codex,
                provider: Provider::Codex,
                status: agent_supervisor_process::route::CandidateStatus::Unavailable,
                reason: Some("codexbar stderr diagnostic secret-line".to_owned()),
                windows: Vec::new(),
                guard: None,
            }],
        },
        decisions: vec![record],
    };

    let outcome = dispatcher.dispatch(&batch)?;
    assert_eq!(outcome, agent_supervisor_runtime::run::WakeupOutcome::Sent);

    let req = server
        .requests()
        .first()
        .cloned()
        .ok_or("expected request")?;
    let body_text = String::from_utf8(req.body.clone())?;
    assert!(!body_text.contains(&secret_raw));
    assert_eq!(
        req.headers.get("authorization"),
        Some(&format!("Bearer {secret_raw}"))
    );

    for forbidden in [
        "acme-corp",
        "Acme Corp",
        "confidential",
        "payroll",
        "src/payroll.rs",
        "comment-secret-999",
        "bitbucket",
        "cursor-agent",
        "grok-4.7",
        "codexbar",
        "summary",
        "event_ids",
        "evaluations",
        "command",
    ] {
        assert!(!body_text.contains(forbidden));
        assert!(!req.raw_headers.contains(forbidden));
    }

    assert_minimal_payload_keys(&body_text, &decision_id)
}

struct LeakingTransport {
    error_text: String,
}

impl WebhookTransport for LeakingTransport {
    fn send(&self, _request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        Err(WebhookError::Transport {
            exit_code: Some(7),
            detail: self.error_text.clone(),
        })
    }
}

#[test]
fn url_validation_rejects_hostile_inputs_and_redacts_secrets_and_queries()
-> Result<(), Box<dyn Error>> {
    for valid in [
        "https://hooks.example.com/v1/routine",
        "https://hooks.example.com:8443/routine?token=opaque",
        "http://127.0.0.1:8080/hook",
        "http://localhost:8080/hook",
        "http://LOCALHOST/hook",
        "http://[::1]:8080/hook",
    ] {
        assert!(WebhookUrl::parse(valid).is_ok(), "expected valid: {valid}");
    }

    for hostile in [
        "",
        "http://hooks.example.com/hook",
        "http://localhost.evil.example/hook",
        "http://127.0.0.1.evil.example/hook",
        "http://evil.example?@127.0.0.1/hook",
        "https://user:pass@hooks.example.com/hook",
        "https://hooks.example.com:0/hook",
        "https://hooks.example.com:70000/hook",
        "https://hooks.example.com/hook\r\nX-Injected: 1",
        "https://hooks.example.com/hook with space",
        "https://hooks.example.com/\"quoted\"",
        "https://hooks.example.com/back\\slash",
        "file:///etc/passwd",
        "ftp://127.0.0.1/hook",
        "https://",
        "https://[::1/hook",
    ] {
        assert!(
            matches!(
                WebhookUrl::parse(hostile),
                Err(WebhookError::InvalidUrl { .. })
            ),
            "expected hostile URL rejection for `{hostile}`"
        );
    }

    for bad_secret in ["", "   ", "\t\n", "abc\ndef"] {
        assert!(
            matches!(
                WebhookSecret::parse(bad_secret),
                Err(WebhookError::InvalidConfig { .. })
            ),
            "expected invalid secret rejection"
        );
    }

    let secret_raw = ephemeral_test_key("redaction-check");
    let raw_url = "https://hooks.example.com/v1/routine?token=query-secret-777#frag";
    let config = WebhookConfig::new(
        WebhookUrl::parse(raw_url)?,
        WebhookSecret::parse(secret_raw.clone())?,
    );
    let debug_config = format!("{config:?}");
    let debug_secret = format!("{:?}", config.secret());
    let display_url = format!("{}", config.url());
    assert!(!debug_config.contains(&secret_raw));
    assert!(!debug_config.contains("query-secret-777"));
    assert!(!debug_secret.contains(&secret_raw));
    assert_eq!(display_url, "https://hooks.example.com/v1/routine");

    let leaking = LeakingTransport {
        error_text: format!("connect failed to {raw_url} with key {secret_raw}\r\n"),
    };
    let dispatcher = WebhookWakeupDispatcher::new(config, leaking);
    let t0 = ts("2026-12-15T14:00:00Z")?;
    let event_id: agent_supervisor_domain::EventId =
        "github:acme/service#42:comment=c-1".parse()?;
    let decision = DecisionRecord::new_pending(
        DecisionId::parse("pr_comment-0123456789abcdef0123456789abcdef")?,
        DecisionKind::parse(KIND_PR_COMMENT)?,
        vec![event_id],
        NonEmptyText::parse("Comment")?,
        t0.clone(),
    )?;
    let batch = WakeupBatch {
        evaluated_at: t0,
        route: agent_supervisor_process::route::RouteDecision {
            agent: Agent::Codex,
            provider: Some(Provider::Codex),
            command: None,
            evaluations: Vec::new(),
        },
        decisions: vec![decision],
    };

    let Err(err) = dispatcher.dispatch(&batch) else {
        return Err("leaking transport must fail".into());
    };
    let err_msg = err.to_string();
    assert!(!err_msg.contains(&secret_raw));
    assert!(!err_msg.contains("query-secret-777"));
    assert!(err_msg.contains("[REDACTED]"));
    assert!(err_msg.contains("https://hooks.example.com/v1/routine"));

    assert_eq!(
        parse_http_status_code("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Created\r\n\r\n")?,
        201
    );
    assert!(matches!(
        parse_http_status_code("not-http"),
        Err(WebhookError::MalformedHttpResponse { .. })
    ));
    Ok(())
}

#[test]
fn env_dispatcher_enforces_mode_and_fails_closed_on_partial_config() -> Result<(), Box<dyn Error>> {
    let secret_raw = ephemeral_test_key("env-check");
    let dry = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::DryRun,
        Duration::from_secs(5),
        |key| match key {
            WEBHOOK_URL_ENV => Some("not-even-a-url".to_owned()),
            _ => None,
        },
    )?;
    assert!(!dry.is_configured());

    let none_live = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(5),
        |_| None,
    )?;
    assert!(!none_live.is_configured());

    let url_only = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(5),
        |key| match key {
            WEBHOOK_URL_ENV => Some("http://127.0.0.1:9000/hook".to_owned()),
            _ => None,
        },
    );
    assert!(matches!(url_only, Err(WebhookError::MissingSecret)));

    let secret_only = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(5),
        |key| match key {
            WEBHOOK_SECRET_ENV => Some(secret_raw.clone()),
            _ => None,
        },
    );
    assert!(matches!(secret_only, Err(WebhookError::MissingUrl)));

    let both = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(5),
        |key| match key {
            WEBHOOK_URL_ENV => Some("http://127.0.0.1:9000/hook".to_owned()),
            WEBHOOK_SECRET_ENV => Some(secret_raw.clone()),
            _ => None,
        },
    )?;
    assert!(both.is_configured());
    Ok(())
}
