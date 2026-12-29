use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::{Value, json};

use crate::support::write_executable;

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
    append_pr_comment(&env.root.join("gh.json"))?;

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
    write_executable(
        &env.root.join("bin/herdr"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"api\" ] && [ \"$2\" = \"snapshot\" ]; then\n  cat '{}'\n  exit 0\nfi\necho 'simulated herdr dispatch failure' >&2\nexit 1\n",
            herdr_file.display()
        ),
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
        env.config_dir.join("prompts/start.md"),
        "Handle comment on {{repo}}.",
    )?;
    fs::write(
        env.config_dir.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement"]
prohibited = ["merge"]

[self_update]
checkout = "{checkout}"

[defaults]
workflows = ["review_comment"]

[workflows.review_comment.steps.reply]
on = ["resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo"]

[contexts.work]
bots = ["alice"]

[contexts.work.repositories."acme/service"]
forge = "github"
policy = "trusted"
user = "alice"
checkout = "{checkout}"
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
    env.cli_with_cargo(cargo_bin, &args)
}

fn append_pr_comment(gh_file: &Path) -> Result<(), Box<dyn Error>> {
    let mut gh: Value = serde_json::from_slice(&fs::read(gh_file)?)?;
    *gh.pointer_mut("/data/r0/pullRequests/nodes/0/updatedAt")
        .ok_or("pr updatedAt")? = json!("2026-12-15T14:05:00Z");
    gh.pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
        .and_then(Value::as_array_mut)
        .ok_or("pr comments array")?
        .push(json!({
            "id": "IC_kwDO_dispatch_fail_trigger",
            "createdAt": "2026-12-15T14:05:00Z",
            "updatedAt": "2026-12-15T14:05:00Z",
            "author": {"login": "bob"}
        }));
    fs::write(gh_file, serde_json::to_vec(&gh)?)?;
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
