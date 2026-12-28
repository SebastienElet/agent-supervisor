use super::*;

fn setup_fake_cli_env(root: &Path) -> Result<(PathBuf, PathBuf, String), Box<dyn Error>> {
    let bin_dir = root.join("bin");
    let state_root = root.join("state");
    let fail = root.join("snapshot-failure");
    fs::create_dir_all(&bin_dir)?;

    let config_dir = state_root.join(".config/agent-supervisor");
    fs::create_dir_all(&config_dir)?;
    fs::write(
        config_dir.join("config.toml"),
        r#"version = 1

[contexts.work.repositories."acme/service"]
forge = "github"
collect = false
policy = "trusted"
user = "work-bot"

[contexts.work.repositories."acme/web"]
forge = "github"
collect = false
policy = "trusted"
user = "work-bot"
"#,
    )?;

    let gh_fixture_file = root.join("gh_body.json");
    let codex_usage_file = root.join("codex_usage.json");
    let codex_guard_file = root.join("codex_guard.json");
    let cursor_usage_file = root.join("cursor_usage.json");
    let herdr_fixture_file = root.join("herdr_snapshot.json");

    fs::write(&herdr_fixture_file, HERDR_EMPTY_FIXTURE)?;
    let mut response: serde_json::Value = serde_json::from_str(GITHUB_COMPLETE_FIXTURE)?;
    for repository in response
        .get_mut("data")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("data")?
        .values_mut()
    {
        if let Some(repository) = repository.as_object_mut() {
            repository.remove("issues");
        }
    }
    fs::write(&gh_fixture_file, serde_json::to_vec(&response)?)?;
    fs::write(&codex_usage_file, CODEX_USAGE_OK)?;
    fs::write(&codex_guard_file, CODEX_GUARD_OK)?;
    let mut cursor_usage: serde_json::Value =
        serde_json::from_str(include_str!("../../fixtures/codexbar/cursor_usage_ok.json"))?;
    *cursor_usage
        .pointer_mut("/0/usage/extraRateWindows/0/window/usedPercent")
        .ok_or("expected Grok Bot usage window")? = serde_json::json!(42.0);
    fs::write(&cursor_usage_file, serde_json::to_string(&cursor_usage)?)?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!(
            "#!/bin/sh\nif [ -f '{}' ]; then exit 1; fi\ncat '{}'\n",
            fail.display(),
            herdr_fixture_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\ncat > /dev/null\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\n",
            gh_fixture_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("codexbar"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ] && [ \"$3\" = \"cursor\" ]; then\n  cat '{}'\n  exit 0\nfi\nif [ \"$1\" = \"usage\" ]; then\n  cat '{}'\n  exit 0\nfi\nif [ \"$1\" = \"guard\" ]; then\n  cat '{}'\n  exit 0\nfi\nexit 1\n",
            cursor_usage_file.display(),
            codex_usage_file.display(),
            codex_guard_file.display()
        ),
    )?;

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        env::var("PATH").unwrap_or_default()
    );
    Ok((state_root, gh_fixture_file, path_env))
}

fn run_cli_with_webhook(
    extra_args: &[&str],
    state_root: &Path,
    path_env: &str,
    webhook_url: Option<&str>,
    webhook_secret: Option<&str>,
) -> Result<std::process::Output, Box<dyn Error>> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"));
    cmd.arg("run")
        .args(extra_args)
        .args([
            "--repo",
            "acme/service",
            "--repo",
            "acme/web",
            "--state-dir",
        ])
        .arg(state_root)
        .env_clear()
        .env("HOME", state_root)
        .env("PATH", path_env);
    match webhook_url {
        Some(url) => {
            cmd.env(WEBHOOK_URL_ENV, url);
        }
        None => {
            cmd.env_remove(WEBHOOK_URL_ENV);
        }
    }
    match webhook_secret {
        Some(secret) => {
            cmd.env(WEBHOOK_SECRET_ENV, secret);
        }
        None => {
            cmd.env_remove(WEBHOOK_SECRET_ENV);
        }
    }
    Ok(cmd.output()?)
}

fn append_gh_comment(gh_fixture_file: &Path, comment_id: &str) -> Result<(), Box<dyn Error>> {
    let mut modified_gh: serde_json::Value = serde_json::from_slice(&fs::read(gh_fixture_file)?)?;
    let comments = modified_gh
        .pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("expected comments array")?;
    comments.push(serde_json::json!({
        "id": comment_id,
        "author": { "login": "reviewer" },
        "createdAt": "2026-12-15T14:05:00Z",
        "updatedAt": "2026-12-15T14:05:00Z"
    }));
    fs::write(gh_fixture_file, serde_json::to_string(&modified_gh)?)?;
    Ok(())
}

#[test]
fn cli_run_reads_webhook_secret_from_env_and_never_sends_in_dry_run() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("cli-webhook-e2e")?;
    let (state_root, gh_fixture_file, path_env) = setup_fake_cli_env(tmp.path())?;
    let secret_raw = ephemeral_test_key("cli-e2e");
    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}"); 2])?;
    let webhook_url = server.url("/bot/webhook");

    let missing_secret_out =
        run_cli_with_webhook(&[], &state_root, &path_env, Some(&webhook_url), None)?;
    assert_eq!(missing_secret_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_secret_out.stderr)
            .contains("AGENT_SUPERVISOR_WEBHOOK_SECRET")
    );

    let dry_run_out = run_cli_with_webhook(
        &["--dry-run", "--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    assert!(dry_run_out.status.success());
    assert!(server.requests().is_empty());

    let baseline_out = run_cli_with_webhook(
        &["--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    assert!(baseline_out.status.success());
    let baseline: RunReport = serde_json::from_slice(&baseline_out.stdout)?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert!(server.requests().is_empty());

    append_gh_comment(&gh_fixture_file, "IC_WEBHOOK_CLI_TEST")?;

    let ordinary = run_cli_with_webhook(
        &["--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    assert!(ordinary.status.success());
    assert_eq!(server.requests().len(), 0);

    fs::write(tmp.path().join("snapshot-failure"), "")?;
    for expected in [0, 0, 1, 1] {
        let failed = run_cli_with_webhook(
            &["--json"],
            &state_root,
            &path_env,
            Some(&webhook_url),
            Some(&secret_raw),
        )?;
        assert_eq!(failed.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&failed.stderr).contains(&secret_raw));
        assert_eq!(server.requests().len(), expected);
    }
    let accepted_req = server
        .requests()
        .first()
        .cloned()
        .ok_or("expected failure alert")?;
    let payload: WebhookPayload = serde_json::from_slice(&accepted_req.body)?;
    let notice = payload.decisions.first().ok_or("expected notice")?;
    assert_eq!(notice.kind, "supervisor_pass_failure");
    assert_eq!(notice.work_id, None);
    assert_eq!(notice.question, None);
    assert_eq!(
        accepted_req.headers.get("authorization"),
        Some(&format!("Bearer {secret_raw}"))
    );
    assert!(!accepted_req.headers.contains_key("x-hub-signature-256"));
    let failure_marker = tmp.path().join("snapshot-failure");
    fs::remove_file(&failure_marker)?;
    let recovered = run_cli_with_webhook(
        &["--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    assert!(recovered.status.success());
    fs::write(&failure_marker, "")?;
    for expected in [1, 1, 2] {
        let failed = run_cli_with_webhook(
            &["--json"],
            &state_root,
            &path_env,
            Some(&webhook_url),
            Some(&secret_raw),
        )?;
        assert_eq!(failed.status.code(), Some(1));
        assert_eq!(server.requests().len(), expected);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_run_delivers_webhook_from_toml_secret_file_and_supports_env_override()
-> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new("cli-webhook-toml")?;
    let (state_root, _, path_env) = setup_fake_cli_env(tmp.path())?;
    let toml_secret = ephemeral_test_key("toml-file");
    let override_secret = ephemeral_test_key("ci-override");
    let toml_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let override_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;

    let config_dir = state_root.join(".config/agent-supervisor");
    let secret_file = config_dir.join("webhook-secret");
    fs::write(&secret_file, format!("{toml_secret}\n"))?;
    fs::set_permissions(&secret_file, fs::Permissions::from_mode(0o600))?;
    fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"version = 1

[webhook]
url = "{}"
timeout_secs = 20
secret_file = "webhook-secret"

[contexts.work.repositories."acme/service"]
forge = "github"
collect = false
policy = "trusted"
user = "work-bot"

[contexts.work.repositories."acme/web"]
forge = "github"
collect = false
policy = "trusted"
user = "work-bot"
"#,
            toml_server.url("/toml/hook"),
        ),
    )?;

    let baseline = run_cli_with_webhook(&["--json"], &state_root, &path_env, None, None)?;
    assert!(
        baseline.status.success(),
        "{}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    let fail = tmp.path().join("snapshot-failure");
    fs::write(&fail, "")?;
    for _ in 0..3 {
        let pass = run_cli_with_webhook(&["--json"], &state_root, &path_env, None, None)?;
        assert_eq!(pass.status.code(), Some(1));
    }
    fs::remove_file(&fail)?;
    let reqs = toml_server.requests();
    assert_eq!(reqs.len(), 1);
    let req = reqs.first().ok_or("expected TOML webhook request")?;
    assert_eq!(req.target, "/toml/hook");
    assert_eq!(
        req.headers.get("authorization"),
        Some(&format!("Bearer {toml_secret}"))
    );

    let override_state = tmp.path().join("override-state");
    let override_cfg = override_state.join(".config/agent-supervisor");
    fs::create_dir_all(&override_cfg)?;
    fs::copy(
        config_dir.join("config.toml"),
        override_cfg.join("config.toml"),
    )?;
    let override_secret_file = override_cfg.join("webhook-secret");
    fs::copy(&secret_file, &override_secret_file)?;
    fs::set_permissions(&override_secret_file, fs::Permissions::from_mode(0o600))?;

    let base2 = run_cli_with_webhook(
        &["--json"],
        &override_state,
        &path_env,
        Some(&override_server.url("/override/hook")),
        Some(&override_secret),
    )?;
    assert!(base2.status.success());
    fs::write(&fail, "")?;
    for _ in 0..3 {
        let pass = run_cli_with_webhook(
            &["--json"],
            &override_state,
            &path_env,
            Some(&override_server.url("/override/hook")),
            Some(&override_secret),
        )?;
        assert_eq!(pass.status.code(), Some(1));
    }
    let ov_reqs = override_server.requests();
    assert_eq!(ov_reqs.len(), 1);
    let ov_req = ov_reqs.first().ok_or("expected overridden request")?;
    assert_eq!(ov_req.target, "/override/hook");
    assert_eq!(
        ov_req.headers.get("authorization"),
        Some(&format!("Bearer {override_secret}"))
    );
    Ok(())
}
