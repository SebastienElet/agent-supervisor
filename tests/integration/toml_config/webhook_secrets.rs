#![cfg(unix)]

use std::{fs, os::unix::fs::symlink, path::PathBuf, time::Duration};

use agent_supervisor_config::{WebhookDestinationConfig, WorkflowConfig};
use agent_supervisor_runtime::webhook::{RoutedWebhookDispatcher, WebhookRoutingConfig};
use agent_supervisor_store::store::RunMode;
use agent_supervisor_webhook::{WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV};

use crate::temp::{TempDir, set_mode};

use super::{TestResult, assert_validate_rejects, run_validate};

#[test]
fn validate_checks_full_config_toml_webhook_and_secret_permissions_without_leaks() -> TestResult {
    let tmp = TempDir::new("toml-cfg-validate-webhook")?;
    let cfg = tmp.join("config");
    fs::create_dir_all(&cfg)?;
    let secret_token = "ultra-sensitive-webhook-token-128";
    let secret_path = cfg.join("webhook-secret");
    fs::write(&secret_path, format!("{secret_token}\n"))?;
    set_mode(&secret_path, 0o600)?;

    fs::write(
        cfg.join("config.toml"),
        r#"version = 1

[webhook]
url = "https://bot.example.com/webhook"
timeout_secs = 20
secret_file = "webhook-secret"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
policy = "trusted"
user = "work-bot"
"#,
    )?;

    let ok = run_validate(&cfg, tmp.path())?;
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let stdout = String::from_utf8(ok.stdout)?;
    assert!(stdout.contains("valid"), "{stdout}");
    assert!(!stdout.contains(secret_token));

    set_mode(&secret_path, 0o400)?;
    let ok_ro = run_validate(&cfg, tmp.path())?;
    assert!(ok_ro.status.success());

    for bad_mode in [0o644, 0o640, 0o604, 0o660, 0o700] {
        set_mode(&secret_path, bad_mode)?;
        assert_validate_rejects(&cfg, tmp.path(), &["0600"], &[secret_token])?;
    }
    Ok(())
}

#[test]
fn validate_rejects_symlinked_secrets_inline_secrets_and_zero_caps() -> TestResult {
    let tmp = TempDir::new("toml-cfg-validate-rejects")?;
    let cfg = tmp.join("config");
    fs::create_dir_all(&cfg)?;
    let secret_token = "ultra-sensitive-webhook-token-128";
    let secret_path = cfg.join("webhook-secret");
    fs::write(&secret_path, format!("{secret_token}\n"))?;
    set_mode(&secret_path, 0o600)?;

    let link = cfg.join("secret-link");
    symlink(&secret_path, &link)?;
    for (body, expected) in [
        (
            r#"version = 1

[webhook]
url = "https://bot.example.com/webhook"
secret_file = "secret-link"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
            "symlink",
        ),
        (
            r#"version = 1

[webhook]
url = "https://bot.example.com/webhook"
secret = "inline-secret-forbidden"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
            "unknown field",
        ),
        (
            r#"version = 1
"$__toml_private_datetime" = { secret = "inline-secret-forbidden" }

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
            "unknown field",
        ),
        (
            r#"version = 1

[caps]
active_agents = 0

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
            "cap active_agents",
        ),
    ] {
        fs::write(cfg.join("config.toml"), body)?;
        assert_validate_rejects(
            &cfg,
            tmp.path(),
            &[expected],
            &[secret_token, "inline-secret-forbidden"],
        )?;
    }
    Ok(())
}

#[test]
fn webhook_toml_resolves_secret_file_and_allows_env_overrides() -> TestResult {
    let tmp = TempDir::new("toml-cfg-webhook-resolve")?;
    let cfg = tmp.join("config");
    fs::create_dir_all(cfg.join("prompts"))?;
    let secret_path = cfg.join("webhook-secret");
    fs::write(&secret_path, "toml-file-secret\n")?;
    set_mode(&secret_path, 0o600)?;

    let routing = WebhookRoutingConfig {
        default_webhook: Some(WebhookDestinationConfig {
            url: Some("https://hooks.example.com/from-toml".to_owned()),
            url_env: None,
            secret_file: Some(PathBuf::from("webhook-secret")),
            secret_env: None,
            timeout_secs: Some(25),
        }),
        config_dir: Some(cfg.clone()),
        ..WebhookRoutingConfig::default()
    };

    let from_toml = RoutedWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(15),
        routing.clone(),
        |_| None,
    )?;
    let _ = from_toml;

    let overridden = RoutedWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(15),
        routing.clone(),
        |key| match key {
            WEBHOOK_URL_ENV => Some("https://ci.example.com/override".to_owned()),
            WEBHOOK_SECRET_ENV => Some("ci-override-secret".to_owned()),
            _ => None,
        },
    )?;
    let _ = overridden;

    set_mode(&secret_path, 0o644)?;
    assert!(
        RoutedWebhookDispatcher::from_env_for_mode_with(
            RunMode::Live,
            Duration::from_secs(15),
            routing.clone(),
            |_| None,
        )
        .is_err()
    );
    assert!(
        RoutedWebhookDispatcher::from_env_for_mode_with(
            RunMode::DryRun,
            Duration::from_secs(15),
            routing,
            |_| None,
        )
        .is_ok()
    );

    set_mode(&secret_path, 0o600)?;
    fs::write(cfg.join("prompts/start.md"), "Work on {{repo}}.\n")?;
    fs::write(
        cfg.join("config.toml"),
        r#"version = 1

[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 10
action = "agent"
prompt = "prompts/start.md"
variables = ["repo"]

[webhooks.work_bot]
url = "https://hooks.example.com/work"
secret_file = "webhook-secret"
timeout_secs = 30

[contexts.work]
webhook = "work_bot"
bots = ["work-bot"]

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;
    let loaded = WorkflowConfig::load(&cfg)?;
    let named_routing =
        WebhookRoutingConfig::from_workflow_config(&loaded, Some("work".to_owned()))
            .with_workflow_config_dir(cfg);
    assert!(
        RoutedWebhookDispatcher::from_env_for_mode_with(
            RunMode::Live,
            Duration::from_secs(15),
            named_routing,
            |_| None,
        )
        .is_ok()
    );
    Ok(())
}
