use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_config::{WebhookDestinationConfig, WorkflowConfig};
use agent_supervisor_runtime::webhook::{RoutedWebhookDispatcher, WebhookRoutingConfig};
use agent_supervisor_store::store::RunMode;
use agent_supervisor_webhook::{WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV};

type TestResult = Result<(), Box<dyn Error>>;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "supervisor-toml-cfg-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn run_bin(args: &[&str], home: &Path) -> Result<Output, Box<dyn Error>> {
    Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .output()?)
}

#[cfg(unix)]
#[test]
fn validate_checks_full_config_toml_webhook_and_secret_permissions_without_leaks() -> TestResult {
    let tmp = TempDir::new("validate-webhook")?;
    let cfg = tmp.0.join("config");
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

    let ok = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let stdout = String::from_utf8(ok.stdout)?;
    assert!(stdout.contains("valid"), "{stdout}");
    assert!(!stdout.contains(secret_token));

    set_mode(&secret_path, 0o400)?;
    let ok_ro = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(ok_ro.status.success());

    for bad_mode in [0o644, 0o640, 0o604, 0o660, 0o700] {
        set_mode(&secret_path, bad_mode)?;
        let out = run_bin(
            &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
            &tmp.0,
        )?;
        assert!(!out.status.success(), "mode {bad_mode:04o} should fail");
        let stderr = String::from_utf8(out.stderr)?;
        assert!(stderr.contains("0600"), "{stderr}");
        assert!(!stderr.contains(secret_token));
        assert!(out.stdout.is_empty());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn validate_rejects_symlinked_secrets_inline_secrets_and_zero_caps() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("validate-rejects")?;
    let cfg = tmp.0.join("config");
    fs::create_dir_all(&cfg)?;
    let secret_token = "ultra-sensitive-webhook-token-128";
    let secret_path = cfg.join("webhook-secret");
    fs::write(&secret_path, format!("{secret_token}\n"))?;
    set_mode(&secret_path, 0o600)?;

    let link = cfg.join("secret-link");
    symlink(&secret_path, &link)?;
    fs::write(
        cfg.join("config.toml"),
        r#"version = 1

[webhook]
url = "https://bot.example.com/webhook"
secret_file = "secret-link"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;
    let sym_out = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!sym_out.status.success());
    let sym_err = String::from_utf8(sym_out.stderr)?;
    assert!(sym_err.contains("symlink"), "{sym_err}");
    assert!(!sym_err.contains(secret_token));

    fs::write(
        cfg.join("config.toml"),
        r#"version = 1

[webhook]
url = "https://bot.example.com/webhook"
secret = "inline-secret-forbidden"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;
    let inline_out = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!inline_out.status.success());
    assert!(String::from_utf8(inline_out.stderr)?.contains("unknown field"));

    fs::write(
        cfg.join("config.toml"),
        r#"version = 1

[caps]
active_agents = 0

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;
    let bad_caps = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!bad_caps.status.success());
    assert!(String::from_utf8(bad_caps.stderr)?.contains("cap active_agents"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn webhook_toml_resolves_secret_file_and_allows_env_overrides() -> TestResult {
    let tmp = TempDir::new("webhook-resolve")?;
    let cfg = tmp.0.join("config");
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

#[test]
fn validate_checks_multi_context_dispatch_uniqueness_and_checkout_paths() -> TestResult {
    let tmp = TempDir::new("validate-multi-context-dispatch")?;
    let cfg = tmp.0.join("config");
    fs::create_dir_all(cfg.join("prompts"))?;
    fs::write(cfg.join("prompts/start.md"), "Work on {{repo}}.\n")?;
    let cfg_str = cfg.to_str().ok_or("path")?;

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

[contexts.work]
bot = "work-bot"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "/tmp/work/service"
policy = "trusted"
user = "work-bot"

[contexts.personal]
bot = "personal-bot"

[contexts.personal.repositories."me/app"]
forge = "github"
checkout = "/tmp/personal/app"
policy = "trusted"
user = "personal-bot"
"#,
    )?;
    let ok = run_bin(&["validate", "--config-dir", cfg_str], &tmp.0)?;
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );

    fs::write(
        cfg.join("config.toml"),
        r#"version = 1

[contexts.work]
bot = "work-bot"

[contexts.work.repositories."acme-corp/shared"]
forge = "github"
checkout = "/tmp/work/shared"
policy = "trusted"
user = "work-bot"

[contexts.personal]
bot = "personal-bot"

[contexts.personal.repositories."acme-corp/shared"]
forge = "github"
checkout = "/tmp/personal/shared"
policy = "trusted"
user = "personal-bot"
"#,
    )?;
    let dup = run_bin(&["validate", "--config-dir", cfg_str], &tmp.0)?;
    assert!(!dup.status.success());
    let dup_err = String::from_utf8(dup.stderr)?;
    assert!(
        dup_err.contains("duplicate repository identity")
            && dup_err.contains("multiple contexts")
            && dup_err.contains("personal")
            && dup_err.contains("work"),
        "{dup_err}"
    );

    fs::write(
        cfg.join("config.toml"),
        r#"version = 1

[contexts.work]
bot = "work-bot"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "relative/service"
policy = "trusted"
user = "work-bot"
"#,
    )?;
    let rel = run_bin(&["validate", "--config-dir", cfg_str], &tmp.0)?;
    assert!(!rel.status.success());
    let rel_err = String::from_utf8(rel.stderr)?;
    assert!(rel_err.contains("checkout"), "{rel_err}");
    Ok(())
}
