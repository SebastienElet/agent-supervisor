use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use agent_supervisor_runtime::{
    run::{RunReport, RunStatus},
    self_update::SelfUpdateStatus,
};
use agent_supervisor_webhook::{WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV, WebhookPayload};
use serde_json::json;

use crate::{
    cli_support::{assert_success_json, assert_success_utf8},
    support::write_executable,
    temp::scrub_supervisor_and_git_env,
    webhook_server::{LocalWebhookServer, PlannedHttpResponse},
};

use super::SelfUpdateCliEnv;

#[test]
fn candidate_rejecting_installed_config_is_not_installed_keeps_running_and_reports_once()
-> Result<(), Box<dyn Error>> {
    let env = SelfUpdateCliEnv::new("config-validation")?;
    let checkout = env.checkout.to_str().ok_or("non-UTF-8 checkout path")?;
    let before_head = env.checkout_head()?;
    let after_v2 = env.push_main("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;

    let fake_cargo = write_strict_candidate_cargo(&env.root.join("bin/fake-cargo"))?;
    env.write_config(Some(&format!(
        "[self_update]\ncheckout = \"{checkout}\"\n\n[caps]\nactive_agents = 3\n"
    )))?;

    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}"); 2])?;
    let webhook_url = server.url("/hook");
    let webhook_secret = "self-update-config-validation-test-secret";

    let installed_bin = env.installed_bin.canonicalize()?;
    let previous_bytes = fs::read(&installed_bin)?;

    let pass1 = run_live_pass_json(&env, &fake_cargo, &webhook_url, webhook_secret, "pass 1")?;
    assert_eq!(pass1.status, RunStatus::BaselineInitialized);
    assert_config_validation_failure(&pass1, &env, &before_head, &installed_bin, &previous_bytes)?;
    let first_reported_at = assert_reported_once_in_status_and_webhook(&env, &server)?;

    let pass2 = run_live_pass_json(&env, &fake_cargo, &webhook_url, webhook_secret, "pass 2")?;
    assert_eq!(pass2.status, RunStatus::Evaluated);
    assert_config_validation_failure(&pass2, &env, &before_head, &installed_bin, &previous_bytes)?;
    assert_eq!(
        server.requests().len(),
        1,
        "same config validation failure must only trigger webhook once"
    );
    let status2 = env.status_json()?;
    assert_eq!(
        status2.pointer("/self_update/at"),
        Some(&first_reported_at),
        "repeated identical failure should keep original status observation"
    );

    env.enable_self_update()?;

    let pass3 = run_live_pass_json(&env, &fake_cargo, &webhook_url, webhook_secret, "pass 3")?;
    assert_eq!(pass3.status, RunStatus::Evaluated);
    let update3 = pass3
        .self_update
        .as_ref()
        .ok_or("expected self_update report on pass 3")?;
    assert_eq!(update3.status, SelfUpdateStatus::Updated, "{update3:?}");
    assert_eq!(update3.to_commit.as_deref(), Some(after_v2.as_str()));
    assert_eq!(env.checkout_head()?, after_v2);
    assert_eq!(server.requests().len(), 1);

    let next_ver = Command::new(&installed_bin).arg("--version").output()?;
    assert!(next_ver.status.success());
    assert_eq!(
        String::from_utf8(next_ver.stdout)?.trim(),
        "agent-supervisor 2.0.0-strict"
    );
    let backup = installed_bin.with_added_extension("self-update-backup");
    fs::rename(backup, &installed_bin)?;
    let status3 = env.status_json()?;
    assert_eq!(
        status3.pointer("/self_update/status"),
        Some(&json!("updated"))
    );
    Ok(())
}

fn assert_config_validation_failure(
    pass: &RunReport,
    env: &SelfUpdateCliEnv,
    before_head: &str,
    installed_bin: &Path,
    previous_bytes: &[u8],
) -> Result<(), Box<dyn Error>> {
    let update = pass
        .self_update
        .as_ref()
        .ok_or("expected self_update report")?;
    assert_eq!(update.status, SelfUpdateStatus::Failed, "{update:?}");
    assert_eq!(update.reason.as_deref(), Some("config_validation_failed"));
    assert!(
        update
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("unknown field `active_agents`")),
        "{update:?}"
    );
    assert_eq!(env.checkout_head()?, before_head);
    assert_eq!(fs::read(installed_bin)?, previous_bytes);
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 1.0.0-initial"
    );
    Ok(())
}

fn assert_reported_once_in_status_and_webhook(
    env: &SelfUpdateCliEnv,
    server: &LocalWebhookServer,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let status = env.status_json()?;
    assert_eq!(
        status.pointer("/self_update/status"),
        Some(&json!("failed"))
    );
    assert_eq!(
        status.pointer("/self_update/reason"),
        Some(&json!("config_validation_failed"))
    );
    let first_reported_at = status
        .pointer("/self_update/at")
        .cloned()
        .ok_or("expected self_update.at")?;

    let human_status = assert_success_utf8(
        &env.cli(&[
            "status",
            "--state-dir",
            env.state_dir.to_str().ok_or("state path")?,
        ])?,
        "human status",
    )?;
    assert_eq!(
        human_status.matches("config_validation_failed").count(),
        1,
        "expected failure reason once in status output:\n{human_status}"
    );

    assert_eq!(server.requests().len(), 1);
    let req = server
        .requests()
        .first()
        .cloned()
        .ok_or("expected webhook request")?;
    let payload: WebhookPayload = serde_json::from_slice(&req.body)?;
    assert_eq!(payload.decisions.len(), 1);
    let notice = payload.decisions.first().ok_or("expected webhook notice")?;
    assert_eq!(notice.kind, "self_update_failure");
    assert_eq!(notice.work_id, None);
    assert!(
        notice.question.as_deref().is_some_and(|text| {
            text.contains("config_validation_failed")
                && text.contains("unknown field `active_agents`")
        }),
        "{notice:?}"
    );
    Ok(first_reported_at)
}

fn run_live_pass_json(
    env: &SelfUpdateCliEnv,
    cargo_bin: &Path,
    webhook_url: &str,
    webhook_secret: &str,
    label: &str,
) -> Result<RunReport, Box<dyn Error>> {
    assert_success_json(
        &run_live_with_webhook(env, cargo_bin, webhook_url, webhook_secret, &["--json"])?,
        label,
    )
}

#[test]
fn failed_self_update_webhook_does_not_fail_pass_and_retries_until_delivered_once()
-> Result<(), Box<dyn Error>> {
    let env = SelfUpdateCliEnv::new("config-validation-webhook-retry")?;
    let checkout = env.checkout.to_str().ok_or("non-UTF-8 checkout path")?;
    let before_head = env.checkout_head()?;
    let _after_v2 = env.push_main("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;

    let fake_cargo = write_strict_candidate_cargo(&env.root.join("bin/fake-cargo"))?;
    env.write_config(Some(&format!(
        "[self_update]\ncheckout = \"{checkout}\"\n\n[caps]\nactive_agents = 3\n"
    )))?;

    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(503, "Service Unavailable", "{}"),
        PlannedHttpResponse::status(200, "OK", "{}"),
    ])?;
    let webhook_url = server.url("/hook");
    let webhook_secret = "self-update-webhook-retry-test-secret";

    let pass1: RunReport = assert_success_json(
        &run_live_with_webhook(&env, &fake_cargo, &webhook_url, webhook_secret, &["--json"])?,
        "pass 1 with failing webhook",
    )?;
    assert_eq!(pass1.status, RunStatus::BaselineInitialized);
    assert_eq!(env.checkout_head()?, before_head);
    assert_eq!(server.requests().len(), 1);

    let pass2: RunReport = assert_success_json(
        &run_live_with_webhook(&env, &fake_cargo, &webhook_url, webhook_secret, &["--json"])?,
        "pass 2 retries webhook",
    )?;
    assert_eq!(pass2.status, RunStatus::Evaluated);
    assert_eq!(server.requests().len(), 2);

    let pass3: RunReport = assert_success_json(
        &run_live_with_webhook(&env, &fake_cargo, &webhook_url, webhook_secret, &["--json"])?,
        "pass 3 suppresses duplicate webhook",
    )?;
    assert_eq!(pass3.status, RunStatus::Evaluated);
    assert_eq!(server.requests().len(), 2);
    Ok(())
}

fn write_strict_candidate_cargo(path: &Path) -> Result<PathBuf, Box<dyn Error>> {
    write_executable(
        path,
        r#"#!/bin/sh
mkdir -p target/release
rm -f target/release/agent-supervisor
cat > target/release/agent-supervisor <<'EOF'
#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "agent-supervisor 2.0.0-strict"
  exit 0
fi
if [ "$1" = "validate" ] && [ "$2" = "--config-dir" ] && [ -n "$3" ]; then
  cfg="$3/config.toml"
  if [ ! -f "$cfg" ]; then
    echo "validate: cannot read \"config.toml\" in $3" >&2
    exit 1
  fi
  if grep -q "active_agents" "$cfg"; then
    echo "validate: config.toml: unknown field \`active_agents\`, expected one of \`open_tasks\`, \`active_per_repo\`" >&2
    exit 1
  fi
  echo "Configuration is valid"
  exit 0
fi
echo "unexpected invocation: $*" >&2
exit 2
EOF
chmod 0755 target/release/agent-supervisor
"#,
    )?;
    Ok(path.to_path_buf())
}

fn run_live_with_webhook(
    env: &SelfUpdateCliEnv,
    cargo_bin: &Path,
    webhook_url: &str,
    webhook_secret: &str,
    extra: &[&str],
) -> Result<Output, Box<dyn Error>> {
    let config = env.config_dir.join("config.toml");
    let mut args = vec![
        "run",
        "--no-issues",
        "--config",
        config.to_str().ok_or("config path")?,
        "--state-dir",
        env.state_dir.to_str().ok_or("state path")?,
    ];
    args.extend_from_slice(extra);
    let mut command = Command::new(&env.installed_bin);
    scrub_supervisor_and_git_env(&mut command);
    Ok(command
        .args(&args)
        .env("PATH", &env.path_env)
        .env("CARGO", cargo_bin)
        .env(WEBHOOK_URL_ENV, webhook_url)
        .env(WEBHOOK_SECRET_ENV, webhook_secret)
        .output()?)
}
