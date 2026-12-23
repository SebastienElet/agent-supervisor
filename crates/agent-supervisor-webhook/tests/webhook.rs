use std::{error::Error, time::Duration};

use agent_supervisor_domain::{Agent, NonEmptyText, Timestamp};
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};
use agent_supervisor_webhook::{
    CurlWebhookTransport, WebhookBatchInput, WebhookConfig, WebhookError, WebhookHttpResponse,
    WebhookPayload, WebhookRequest, WebhookSecret, WebhookTransport, WebhookUrl,
    WebhookWakeupDispatcher, parse_http_status_code,
};

type TestResult = Result<(), Box<dyn Error>>;

struct RecordingTransport {
    status_code: u16,
}

impl WebhookTransport for RecordingTransport {
    fn send(&self, _request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        Ok(WebhookHttpResponse {
            status_code: self.status_code,
        })
    }
}

struct LeakingTransport(String);

impl WebhookTransport for LeakingTransport {
    fn send(&self, _request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        Err(WebhookError::Transport {
            exit_code: Some(7),
            detail: self.0.clone(),
        })
    }
}

fn sample_decision(at: &Timestamp) -> Result<DecisionRecord, Box<dyn Error>> {
    Ok(DecisionRecord::new_pending(
        DecisionId::parse("pr_comment-0123456789abcdef0123456789abcdef")?,
        DecisionKind::parse("pr_comment")?,
        vec!["github:acme/service#42:comment=c-1".parse()?],
        NonEmptyText::parse("Confidential summary must stay out of webhook payload")?,
        at.clone(),
    )?)
}

#[test]
fn payload_excludes_sensitive_content_and_dispatcher_redacts_errors() -> TestResult {
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let decision = sample_decision(&at)?;
    let batch = WebhookBatchInput {
        evaluated_at: &at,
        recommended_agent: Agent::Codex,
        decisions: std::slice::from_ref(&decision),
    };

    let payload = WebhookPayload::from_batch(&batch)?;
    let json = String::from_utf8(payload.to_json_bytes()?)?;
    assert!(!json.contains("Confidential"));
    assert!(!json.contains("acme/service"));

    let secret = "unit-secret-token";
    let raw_url = "https://hooks.example.com/hook?token=query-secret";
    let config = WebhookConfig::new(WebhookUrl::parse(raw_url)?, WebhookSecret::parse(secret)?);

    let ok = WebhookWakeupDispatcher::new(config.clone(), RecordingTransport { status_code: 202 })
        .send_batch(&batch)?;
    assert_eq!(ok.status_code, 202);
    assert_eq!(ok.delivery_id, payload.delivery_id);

    let rejected =
        WebhookWakeupDispatcher::new(config.clone(), RecordingTransport { status_code: 503 })
            .send_batch(&batch);
    assert!(matches!(
        rejected,
        Err(WebhookError::HttpStatus { status_code: 503 })
    ));

    let leaked = WebhookWakeupDispatcher::new(
        config,
        LeakingTransport(format!("failed {raw_url} with {secret}")),
    )
    .send_batch(&batch);
    let Err(err) = leaked else {
        return Err("expected transport error".into());
    };
    let rendered = err.to_string();
    assert!(!rendered.contains(secret));
    assert!(!rendered.contains("query-secret"));
    assert!(rendered.contains("[REDACTED]"));
    Ok(())
}

#[test]
fn url_and_http_status_validation_fail_closed() -> TestResult {
    assert!(matches!(
        WebhookUrl::parse("http://hooks.example.com/hook"),
        Err(WebhookError::InvalidUrl { .. })
    ));
    assert!(WebhookUrl::parse("http://127.0.0.1:8080/hook").is_ok());
    assert_eq!(
        parse_http_status_code("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n")?,
        204
    );
    assert!(matches!(
        CurlWebhookTransport::new(Duration::ZERO),
        Err(WebhookError::InvalidConfig { .. })
    ));
    Ok(())
}

#[test]
fn named_destination_env_vars_fail_closed_and_delivery_tracks_route_metadata() -> TestResult {
    let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let decision = sample_decision(&at)?;
    let batch = WebhookBatchInput {
        evaluated_at: &at,
        recommended_agent: Agent::Codex,
        decisions: std::slice::from_ref(&decision),
    };

    assert!(
        WebhookConfig::optional_from_env_vars_with("work", "WORK_URL", "WORK_SECRET", |_| None)?
            .is_none()
    );

    let missing_secret =
        WebhookConfig::optional_from_env_vars_with("work", "WORK_URL", "WORK_SECRET", |key| {
            (key == "WORK_URL").then(|| "https://hooks.example.com/work".to_owned())
        });
    let Err(err) = missing_secret else {
        return Err("expected missing secret error".into());
    };
    assert!(err.to_string().contains("work"));
    assert!(err.to_string().contains("WORK_SECRET"));

    let secret = "super-secret-work-token";
    let missing_url =
        WebhookConfig::optional_from_env_vars_with("work", "WORK_URL", "WORK_SECRET", |key| {
            (key == "WORK_SECRET").then(|| secret.to_owned())
        });
    let Err(err) = missing_url else {
        return Err("expected missing url error".into());
    };
    assert!(err.to_string().contains("WORK_URL"));
    assert!(!err.to_string().contains(secret));

    let config =
        WebhookConfig::optional_from_env_vars_with("work", "WORK_URL", "WORK_SECRET", |key| {
            match key {
                "WORK_URL" => Some("https://hooks.example.com/work".to_owned()),
                "WORK_SECRET" => Some(secret.to_owned()),
                _ => None,
            }
        })?
        .ok_or("expected configured destination")?;
    let delivery = WebhookWakeupDispatcher::new(config, RecordingTransport { status_code: 200 })
        .send_batch(&batch)?
        .with_route("work", "work_bot");
    assert_eq!(delivery.destination.as_deref(), Some("work_bot"));
    assert_eq!(delivery.context.as_deref(), Some("work"));
    assert_eq!(delivery.decisions, vec![decision.id().clone()]);

    let legacy: agent_supervisor_webhook::WebhookDelivery =
        serde_json::from_str(r#"{"status_code":202,"delivery_id":"demo"}"#)?;
    assert_eq!(legacy.destination, None);
    assert_eq!(legacy.context, None);
    assert!(legacy.decisions.is_empty());
    Ok(())
}
