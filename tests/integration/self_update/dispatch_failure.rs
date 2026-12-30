use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, HumanDecisionContext, RunLockAcquisition, RunMode,
    StateStore,
};
use agent_supervisor_webhook::{WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV};
use serde_json::{Value, json};

use crate::{
    fakes::{CODEX_GUARD_OK, CODEX_USAGE_OK, CURSOR_USAGE_OK},
    support::write_executable,
    temp::scrub_supervisor_and_git_env,
    tools::write_fake_codexbar,
};

use super::SelfUpdateCliEnv;

#[test]
fn live_pass_runs_self_update_and_preserves_failure_exit_on_wakeup_dispatch_error()
-> Result<(), Box<dyn Error>> {
    let env = SelfUpdateCliEnv::new("dispatch-failure")?;
    let fake_cargo = configure_failing_dispatch_env(&env)?;

    let baseline = run_live_with_cargo(&env, &fake_cargo, &["--json"])?;
    assert!(
        baseline.status.success(),
        "baseline failed: {}",
        String::from_utf8_lossy(&baseline.stderr)
    );

    let after_v2 = env.push_main("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    seed_pending_notification(&env.state_dir)?;

    let failed_pass = run_live_with_cargo(&env, &fake_cargo, &[])?;
    assert_eq!(
        failed_pass.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&failed_pass.stdout),
        String::from_utf8_lossy(&failed_pass.stderr)
    );
    let stderr = String::from_utf8(failed_pass.stderr)?;
    assert!(
        stderr.contains("wakeup dispatch failed"),
        "expected wakeup dispatch failure on stderr: {stderr}"
    );
    assert!(
        stderr.contains("self_update: updated"),
        "expected self_update outcome on stderr: {stderr}"
    );

    verify_failed_pass_self_update_observability(&env, &after_v2)
}

fn configure_failing_dispatch_env(env: &SelfUpdateCliEnv) -> Result<PathBuf, Box<dyn Error>> {
    let checkout = env.checkout.to_str().ok_or("non-UTF-8 checkout path")?;
    let herdr_file = env.root.join("herdr.json");
    let gh_file = env.root.join("gh.json");
    let fake_cargo = env.root.join("bin/fake-cargo");
    write_executable(
        &env.root.join("bin/gh"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"api\" ] && [ \"$2\" = \"graphql\" ]; then\n  cat > /dev/null\n  printf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\n  cat '{}'\n  exit 0\nfi\necho '{{\"head\":{{\"sha\":\"1111111111111111111111111111111111111111\"}}}}'\n",
            gh_file.display()
        ),
    )?;
    fs::write(
        &herdr_file,
        include_str!("../../fixtures/herdr/snapshot_mixed_statuses.json"),
    )?;
    write_executable(
        &env.root.join("bin/herdr"),
        &format!("#!/bin/sh\ncat '{}'\n", herdr_file.display()),
    )?;
    write_executable(
        &env.root.join("bin/curl"),
        "#!/bin/sh\necho 'simulated webhook transport failure' >&2\nexit 7\n",
    )?;
    let mut cursor_usage: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    *cursor_usage
        .pointer_mut("/0/usage/extraRateWindows/0/window/usedPercent")
        .ok_or("cursor usage window")? = json!(42.0);
    write_fake_codexbar(
        env.root.path(),
        &env.root.join("bin"),
        CODEX_USAGE_OK,
        CODEX_GUARD_OK,
        Some(&cursor_usage.to_string()),
    )?;
    write_executable(
        &fake_cargo,
        r#"#!/bin/sh
mkdir -p target/release
cat > target/release/agent-supervisor <<'EOF'
#!/bin/sh
echo "agent-supervisor 2.0.0-simulated"
EOF
chmod 0755 target/release/agent-supervisor
"#,
    )?;
    fs::write(
        env.config_dir.join("config.toml"),
        format!(
            r#"version = 1

[self_update]
checkout = "{checkout}"

[contexts.work]
bots = ["alice"]

[contexts.work.repositories."acme/service"]
forge = "github"
policy = "trusted"
user = "alice"
"#
        ),
    )?;
    Ok(fake_cargo)
}

fn run_live_with_cargo(
    env: &SelfUpdateCliEnv,
    cargo_bin: &Path,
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
        .env(WEBHOOK_URL_ENV, "https://webhook.example.invalid/hook")
        .env(WEBHOOK_SECRET_ENV, "test-secret-0123456789abcdef")
        .output()?)
}

fn seed_pending_notification(state_dir: &Path) -> Result<(), Box<dyn Error>> {
    let store = StateStore::new(state_dir, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("run lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("baseline state")?;
    let id = DecisionId::parse("agent_question-global-webhook-test")?;
    let decision = DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("agent_question")?,
        vec!["herdr:status=blocked:seq=288:terminal=term_0001".parse()?],
        NonEmptyText::parse("Agent asked an operator question")?,
        Timestamp::parse("2026-12-15T14:05:00Z")?,
    )?;
    let ctx: HumanDecisionContext = serde_json::from_value(json!({
        "work_id": "acme/service#41",
        "question": "Proceed with deployment?",
        "explicit": true
    }))?;
    state.insert_pending_decision(decision)?;
    state.set_decision_human_context(&id, ctx)?;
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

fn verify_failed_pass_self_update_observability(
    env: &SelfUpdateCliEnv,
    after_v2: &str,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(env.checkout_head()?, after_v2);
    let installed_bin = env.installed_bin.canonicalize()?;
    let updated_ver = Command::new(&installed_bin).arg("--version").output()?;
    assert!(updated_ver.status.success());
    assert_eq!(
        String::from_utf8(updated_ver.stdout)?.trim(),
        "agent-supervisor 2.0.0-simulated"
    );
    let backup = installed_bin.with_added_extension("self-update-backup");
    assert!(
        backup.is_file(),
        "expected backup alongside installed binary"
    );
    fs::rename(backup, &installed_bin)?;

    let status = env.status_json()?;
    assert_eq!(
        status.pointer("/last_attempt/outcome"),
        Some(&json!("failed"))
    );
    assert_eq!(
        status.pointer("/last_attempt/failed_wakeup"),
        Some(&json!(true))
    );
    assert_eq!(
        status.pointer("/last_attempt/errors"),
        Some(&json!(["wakeup_delivery_failed"]))
    );
    assert_eq!(
        status.pointer("/last_attempt/self_update/status"),
        Some(&json!("updated"))
    );
    assert_eq!(
        status.pointer("/self_update/status"),
        Some(&json!("updated"))
    );
    assert_eq!(
        status.pointer("/self_update/to_commit"),
        Some(&json!(after_v2))
    );

    let observations_view = env.top_snapshot("observations")?;
    assert!(
        observations_view.contains("Self-update"),
        "expected Self-update in observations view: {observations_view}"
    );
    let attention_view = env.top_snapshot("attention")?;
    assert!(
        attention_view.contains("wakeup_delivery_failed"),
        "expected wakeup_delivery_failed in attention view: {attention_view}"
    );
    Ok(())
}
