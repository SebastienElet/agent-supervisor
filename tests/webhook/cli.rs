use super::*;

fn setup_fake_cli_env(root: &Path) -> Result<(PathBuf, PathBuf, String), Box<dyn Error>> {
    let bin_dir = root.join("bin");
    let state_root = root.join("state");
    fs::create_dir_all(&bin_dir)?;

    let config_dir = state_root.join(".config/agent-supervisor");
    fs::create_dir_all(&config_dir)?;
    fs::write(
        config_dir.join("sources.json"),
        serde_json::to_vec(&serde_json::json!({
            "planning": {"repositories": {
                "acme/service": {"policy": "trusted", "user": "work-bot"},
                "acme/web": {"policy": "trusted", "user": "work-bot"}
            }}
        }))?,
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
        serde_json::from_str(include_str!("../fixtures/codexbar/cursor_usage_ok.json"))?;
    *cursor_usage
        .pointer_mut("/0/usage/extraRateWindows/0/window/usedPercent")
        .ok_or("expected Grok Bot usage window")? = serde_json::json!(42.0);
    fs::write(&cursor_usage_file, serde_json::to_string(&cursor_usage)?)?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!("#!/bin/sh\ncat '{}'\n", herdr_fixture_file.display()),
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
fn dry_run_simulates_without_calling_dispatcher_with_webhook_env_set() -> Result<(), Box<dyn Error>>
{
    if env::var_os("AGENT_SUPERVISOR_TEST_DRY_RUN_WEBHOOK").is_none() {
        let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
        let output = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "dry_run_simulates_without_calling_dispatcher_with_webhook_env_set",
            ])
            .env("AGENT_SUPERVISOR_TEST_DRY_RUN_WEBHOOK", "1")
            .env(WEBHOOK_URL_ENV, server.url("/hook"))
            .env(WEBHOOK_SECRET_ENV, ephemeral_test_key("dry-run"))
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(server.requests().is_empty());
        return Ok(());
    }

    let tmp = TempDir::new("dry-run-configured-webhook")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let dispatcher =
        EnvWebhookDispatcher::from_env_for_mode(RunMode::Live, Duration::from_secs(5))?;
    assert!(dispatcher.is_configured());
    let t0 = ts("2026-12-15T14:00:00Z")?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &dispatcher)?;
    let t1 = ts("2026-12-15T14:02:00Z")?;
    let report = run_pr_pass(
        &store,
        &t1,
        Vec::new(),
        vec![comment("dry-comment", "reviewer", &t1)?],
        &dispatcher,
    )?;
    assert_eq!(report.counters.wakeups, 1);
    assert_eq!(report.sent_decisions.len(), 1);
    assert_single_decision_status(&store, DecisionStatus::Sent)?;
    Ok(())
}

#[test]
fn cli_run_reads_webhook_secret_from_env_and_never_sends_in_dry_run() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("cli-webhook-e2e")?;
    let (state_root, gh_fixture_file, path_env) = setup_fake_cli_env(tmp.path())?;
    let secret_raw = ephemeral_test_key("cli-e2e");
    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(500, "Internal Server Error", "{}"),
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
    ])?;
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

    let pass2_out = run_cli_with_webhook(
        &["--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    let pass2_stdout = String::from_utf8_lossy(&pass2_out.stdout);
    let pass2_stderr = String::from_utf8_lossy(&pass2_out.stderr);
    assert!(!pass2_stdout.contains(&secret_raw));
    assert!(!pass2_stderr.contains(&secret_raw));

    if server.requests().is_empty() {
        assert!(pass2_out.status.success());
        let report2: RunReport = serde_json::from_slice(&pass2_out.stdout)?;
        assert_eq!(report2.counters.decisions_created, 1);
        assert!(report2.wakeup_deferral.is_some());
        return Ok(());
    }

    assert_eq!(pass2_out.status.code(), Some(1));
    assert!(pass2_stderr.contains("500"));
    assert_single_decision_status(
        &StateStore::new(&state_root, RunMode::Live),
        DecisionStatus::Pending,
    )?;

    let pass3_out = run_cli_with_webhook(
        &["--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    assert!(pass3_out.status.success());
    let report3: RunReport = serde_json::from_slice(&pass3_out.stdout)?;
    assert_eq!(report3.counters.wakeups, 1);
    assert_eq!(report3.sent_decisions.len(), 1);
    assert_eq!(server.requests().len(), 2);

    let accepted_req = server
        .requests()
        .get(1)
        .cloned()
        .ok_or("expected accepted request")?;
    assert_eq!(
        accepted_req.headers.get("authorization"),
        Some(&format!("Bearer {secret_raw}"))
    );
    assert!(!accepted_req.headers.contains_key("x-hub-signature-256"));
    Ok(())
}

#[test]
fn decision_attempt_and_last_claim_number_are_reflected_in_payload_metadata()
-> Result<(), Box<dyn Error>> {
    let t0 = ts("2026-12-15T10:00:00Z")?;
    let t1 = ts("2026-12-15T10:01:00Z")?;
    let t2 = ts("2026-12-15T10:02:00Z")?;
    let t3 = ts("2026-12-15T10:35:00Z")?;
    let event_id: agent_supervisor_domain::EventId =
        "github:acme/service#42:comment=c-1".parse()?;
    let mut record = DecisionRecord::new_pending(
        DecisionId::parse("pr_comment-0123456789abcdef0123456789abcdef")?,
        DecisionKind::parse(KIND_PR_COMMENT)?,
        vec![event_id],
        NonEmptyText::parse("Comment")?,
        t0,
    )?;
    record.mark_sent(t1)?;
    let claim_one = NonZeroU64::new(1).ok_or("non-zero")?;
    record.mark_claimed(claim_one, t2)?;
    record.requeue_pending(t3.clone(), NonEmptyText::parse("expired lease")?)?;

    let batch = WakeupBatch {
        evaluated_at: t3,
        route: agent_supervisor_process::route::RouteDecision {
            agent: Agent::Codex,
            provider: Some(Provider::Codex),
            command: None,
            evaluations: Vec::new(),
        },
        decisions: vec![record],
    };

    let payload = WebhookPayload::from_batch(&batch)?;
    let meta = payload.decisions.first().ok_or("expected meta")?;
    assert_eq!(meta.attempt, 2);
    assert_eq!(meta.last_claim_number, Some(claim_one));
    Ok(())
}
