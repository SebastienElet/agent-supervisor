use std::error::Error;

use agent_supervisor_runtime::run::RunReport;
use agent_supervisor_webhook::{WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV, WebhookPayload};

use crate::{
    fakes::ephemeral_test_key,
    webhook_server::{LocalWebhookServer, PlannedHttpResponse},
};

use super::routing::{RoutingCliEnv, assert_two_context_requests};

const TWO_CONTEXT_WEBHOOKS_TOML: &str = r#"
[webhooks.work_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_WORK"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_WORK"

[webhooks.personal_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_PERSONAL"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_PERSONAL"
"#;

fn assert_two_context_inspect_surfaces(
    env: &RoutingCliEnv,
    extra_outputs: &[&str],
    forbidden: &[&str],
) -> Result<(), Box<dyn Error>> {
    let explain_json_text = String::from_utf8(env.inspect_cli(&["explain", "--json"])?.stdout)?;
    let explain_val: serde_json::Value = serde_json::from_str(&explain_json_text)?;
    assert_eq!(
        explain_val
            .get("deliveries")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(2)
    );
    let explain_human = String::from_utf8(env.inspect_cli(&["explain"])?.stdout)?;
    assert!(
        explain_human.contains("destination=work_bot"),
        "{explain_human}"
    );
    assert!(
        explain_human.contains("destination=personal_bot"),
        "{explain_human}"
    );
    let top_webhooks = String::from_utf8(
        env.inspect_cli(&["top", "--snapshot", "--view", "webhooks"])?
            .stdout,
    )?;
    assert!(
        top_webhooks.contains("work_bot · HTTP 200"),
        "{top_webhooks}"
    );
    assert!(
        top_webhooks.contains("personal_bot · HTTP 202"),
        "{top_webhooks}"
    );
    let top_attention = String::from_utf8(
        env.inspect_cli(&["top", "--snapshot", "--view", "attention"])?
            .stdout,
    )?;
    let status_text = String::from_utf8(env.inspect_cli(&["status", "--json"])?.stdout)?;
    let status_val: serde_json::Value = serde_json::from_str(&status_text)?;
    assert_eq!(
        status_val
            .get("deliveries")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(2),
        "{status_text}"
    );
    let status_human = String::from_utf8(env.inspect_cli(&["status"])?.stdout)?;
    assert!(
        status_human.contains("work_bot"),
        "expected work_bot in status:\n{status_human}"
    );
    assert!(
        status_human.contains("personal_bot"),
        "expected personal_bot in status:\n{status_human}"
    );

    let mut surfaces: Vec<&str> = extra_outputs.to_vec();
    surfaces.extend([
        explain_json_text.as_str(),
        explain_human.as_str(),
        top_webhooks.as_str(),
        top_attention.as_str(),
        status_text.as_str(),
        status_human.as_str(),
    ]);
    env.assert_no_leaks(&surfaces, forbidden)
}

#[test]
fn cli_routes_two_contexts_to_two_destinations_and_surfaces_them_without_leaking_secrets()
-> Result<(), Box<dyn Error>> {
    let env = RoutingCliEnv::new("two-contexts-cli", TWO_CONTEXT_WEBHOOKS_TOML)?;
    let work_secret = ephemeral_test_key("work-ctx");
    let personal_secret = ephemeral_test_key("personal-ctx");
    let work_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let personal_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(202, "Accepted", "{}")])?;
    let work_url = work_server.url("/work/hook");
    let personal_url = personal_server.url("/personal/hook");
    let envs = [
        ("AGENT_SUPERVISOR_WEBHOOK_URL_WORK", work_url.as_str()),
        ("AGENT_SUPERVISOR_WEBHOOK_SECRET_WORK", work_secret.as_str()),
        (
            "AGENT_SUPERVISOR_WEBHOOK_URL_PERSONAL",
            personal_url.as_str(),
        ),
        (
            "AGENT_SUPERVISOR_WEBHOOK_SECRET_PERSONAL",
            personal_secret.as_str(),
        ),
    ];

    let baseline = env.run_cli(&["--json"], &envs)?;
    assert!(
        baseline.status.success(),
        "{}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    env.append_comment("r0", "IC_WORK_CTX_1")?;
    env.append_comment("r1", "IC_PERSONAL_CTX_1")?;

    let pass = env.run_cli(&["--json"], &envs)?;
    assert!(
        pass.status.success(),
        "{}",
        String::from_utf8_lossy(&pass.stderr)
    );
    let pass_stdout = String::from_utf8(pass.stdout)?;
    let pass_stderr = String::from_utf8(pass.stderr)?;
    let report: RunReport = serde_json::from_str(&pass_stdout)?;
    assert_eq!(report.counters.wakeups, 2);
    assert_eq!(report.sent_decisions.len(), 2);
    assert_eq!(report.webhook_deliveries.len(), 2);
    assert_two_context_requests(
        &work_server,
        &personal_server,
        &work_secret,
        &personal_secret,
    )?;

    assert_two_context_inspect_surfaces(
        &env,
        &[&pass_stdout, &pass_stderr],
        &[&work_secret, &personal_secret, &work_url, &personal_url],
    )
}

#[test]
fn cli_preserves_single_webhook_when_no_per_context_destination_is_configured()
-> Result<(), Box<dyn Error>> {
    let env = RoutingCliEnv::new("legacy-single-cli", "")?;
    let legacy_secret = ephemeral_test_key("legacy-only");
    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let legacy_url = server.url("/legacy/hook");
    let envs = [
        (WEBHOOK_URL_ENV, legacy_url.as_str()),
        (WEBHOOK_SECRET_ENV, legacy_secret.as_str()),
    ];

    let baseline = env.run_cli(&["--json"], &envs)?;
    assert!(
        baseline.status.success(),
        "{}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    env.append_comment("r0", "IC_LEGACY_1")?;
    env.append_comment("r1", "IC_LEGACY_2")?;

    let pass = env.run_cli(&[], &envs)?;
    assert!(
        pass.status.success(),
        "{}",
        String::from_utf8_lossy(&pass.stderr)
    );
    let pass_human = String::from_utf8(pass.stdout)?;
    assert!(
        pass_human.contains("destination=default (AGENT_SUPERVISOR_WEBHOOK_URL)"),
        "{pass_human}"
    );
    assert!(!pass_human.contains(&legacy_secret));
    assert!(!pass_human.contains(&legacy_url));

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let req = reqs.first().ok_or("legacy request")?;
    let payload: WebhookPayload = serde_json::from_slice(&req.body)?;
    assert_eq!(payload.decision_count, 2);
    assert_eq!(
        req.headers.get("authorization"),
        Some(&format!("Bearer {legacy_secret}"))
    );

    let explain_out = env.inspect_cli(&["explain"])?;
    assert!(explain_out.status.success());
    let explain_human = String::from_utf8(explain_out.stdout)?;
    assert!(
        explain_human.contains("destination=default (AGENT_SUPERVISOR_WEBHOOK_URL)"),
        "{explain_human}"
    );

    let top_out = env.inspect_cli(&["top", "--snapshot", "--view", "webhooks"])?;
    assert!(top_out.status.success());
    let top_text = String::from_utf8(top_out.stdout)?;
    assert!(top_text.contains("Grok Bot · HTTP 200"), "{top_text}");
    assert!(!top_text.contains(&legacy_secret));
    assert!(!top_text.contains(&legacy_url));
    Ok(())
}
