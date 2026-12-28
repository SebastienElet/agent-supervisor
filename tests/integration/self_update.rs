use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use agent_supervisor_runtime::{run::RunReport, self_update::SelfUpdateStatus};
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct SelfUpdateCliEnv {
    root: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    checkout: PathBuf,
    writer: PathBuf,
    symlink_bin: PathBuf,
    installed_bin: PathBuf,
    path_env: String,
    cargo_bin: PathBuf,
}

impl SelfUpdateCliEnv {
    fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "supervisor-cli-self-update-{name}-{}-{id}",
            std::process::id()
        ));
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        let bin_dir = root.join("bin");
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        let remote = root.join("origin.git");
        let checkout = root.join("checkout");
        let writer = root.join("writer");
        fs::create_dir_all(&bin_dir)?;
        fs::create_dir_all(config_dir.join("prompts"))?;

        git(
            &root,
            &["init", "--bare", "--initial-branch=main", "origin.git"],
        )?;
        let remote_str = remote.to_str().ok_or("non-UTF-8 remote path")?;
        git(&root, &["clone", remote_str, "writer"])?;
        git(&writer, &["config", "user.name", "Test Bot"])?;
        git(&writer, &["config", "user.email", "test@example.invalid"])?;
        write_crate(
            &writer,
            "1.0.0",
            "println!(\"agent-supervisor 1.0.0-initial\");",
        )?;
        git(&writer, &["add", "."])?;
        git(&writer, &["commit", "-m", "chore: initial release"])?;
        git(&writer, &["push", "-u", "origin", "main"])?;

        git(&root, &["clone", remote_str, "checkout"])?;
        git(&checkout, &["config", "user.name", "Test Bot"])?;
        git(&checkout, &["config", "user.email", "test@example.invalid"])?;

        let cargo_bin = PathBuf::from(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        install_cached_initial_binary(&cargo_bin, &checkout)?;

        let symlink_bin = root.join("installed-agent-supervisor");
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            checkout
                .join("target")
                .join("release")
                .join("agent-supervisor"),
            &symlink_bin,
        )?;

        let installed_bin = bin_dir.join(format!("agent-supervisor{}", env::consts::EXE_SUFFIX));
        fs::copy(env!("CARGO_BIN_EXE_agent-supervisor"), &installed_bin)?;
        write_fake_tools(&root, &bin_dir)?;
        let path_env = format!(
            "{}:{}",
            bin_dir.display(),
            env::var("PATH").unwrap_or_default()
        );

        let instance = Self {
            root,
            config_dir,
            state_dir,
            checkout,
            writer,
            symlink_bin,
            installed_bin,
            path_env,
            cargo_bin,
        };
        instance.write_config(None)?;
        Ok(instance)
    }

    fn write_config(&self, self_update_toml: Option<&str>) -> Result<(), Box<dyn Error>> {
        fs::write(
            self.config_dir.join("prompts/start.md"),
            "Work on {{repo}}.",
        )?;
        let extra = self_update_toml.unwrap_or_default();
        fs::write(
            self.config_dir.join("config.toml"),
            format!(
                r#"version = 1
skills = ["implement"]
prohibited = ["merge"]
{extra}
[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo"]

[contexts.work]
bots = ["work-bot"]

[contexts.work.repositories."acme/service"]
forge = "github"
policy = "observe"
"#
            ),
        )?;
        Ok(())
    }

    fn enable_self_update(&self) -> Result<(), Box<dyn Error>> {
        let checkout = self.checkout.to_str().ok_or("non-UTF-8 checkout path")?;
        self.write_config(Some(&format!("[self_update]\ncheckout = \"{checkout}\"\n")))
    }

    fn push_main(&self, version: &str, body: &str) -> Result<String, Box<dyn Error>> {
        write_crate(&self.writer, version, body)?;
        git(&self.writer, &["add", "."])?;
        git(&self.writer, &["commit", "-m", &format!("feat: {version}")])?;
        git(&self.writer, &["push", "origin", "main"])?;
        git_stdout(&self.writer, &["rev-parse", "HEAD"])
    }

    fn checkout_head(&self) -> Result<String, Box<dyn Error>> {
        git_stdout(&self.checkout, &["rev-parse", "HEAD"])
    }

    fn run_installed_binary(&self) -> Result<String, Box<dyn Error>> {
        let output = Command::new(&self.symlink_bin).arg("--version").output()?;
        if !output.status.success() {
            return Err(format!(
                "installed binary failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn cli(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        let mut command = Command::new(&self.installed_bin);
        for (key, _) in env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("AGENT_SUPERVISOR_") || name.starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        command
            .args(args)
            .env("PATH", &self.path_env)
            .env("CARGO", &self.cargo_bin)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        Ok(command.output()?)
    }

    fn run_pass_json(&self) -> Result<RunReport, Box<dyn Error>> {
        let config = self.config_dir.join("config.toml");
        let output = self.cli(&[
            "run",
            "--observation-only",
            "--no-issues",
            "--json",
            "--config",
            config.to_str().ok_or("config path")?,
            "--state-dir",
            self.state_dir.to_str().ok_or("state path")?,
        ])?;
        assert!(
            output.status.success(),
            "run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn run_pass_human(&self) -> Result<String, Box<dyn Error>> {
        let config = self.config_dir.join("config.toml");
        let output = self.cli(&[
            "run",
            "--observation-only",
            "--no-issues",
            "--config",
            config.to_str().ok_or("config path")?,
            "--state-dir",
            self.state_dir.to_str().ok_or("state path")?,
        ])?;
        assert!(
            output.status.success(),
            "run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    fn status_json(&self) -> Result<Value, Box<dyn Error>> {
        let output = self.cli(&[
            "status",
            "--json",
            "--state-dir",
            self.state_dir.to_str().ok_or("state path")?,
        ])?;
        assert!(
            output.status.success(),
            "status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn top_snapshot(&self, view: &str) -> Result<String, Box<dyn Error>> {
        let output = self.cli(&[
            "top",
            "--snapshot",
            "--view",
            view,
            "--state-dir",
            self.state_dir.to_str().ok_or("state path")?,
        ])?;
        assert!(
            output.status.success(),
            "top failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }
}

impl Drop for SelfUpdateCliEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_fake_tools(root: &Path, bin_dir: &Path) -> Result<(), Box<dyn Error>> {
    let herdr_file = root.join("herdr.json");
    let gh_file = root.join("gh.json");
    let codex_usage_file = root.join("codex_usage.json");
    let codex_guard_file = root.join("codex_guard.json");

    fs::write(
        &herdr_file,
        include_str!("../fixtures/herdr/snapshot_no_agents.json"),
    )?;
    let mut gh: Value =
        serde_json::from_str(include_str!("../fixtures/github_graphql_complete.json"))?;
    for repo in gh
        .get_mut("data")
        .and_then(Value::as_object_mut)
        .ok_or("gh data")?
        .values_mut()
    {
        if let Some(repo) = repo.as_object_mut() {
            repo.remove("issues");
        }
    }
    fs::write(&gh_file, serde_json::to_vec(&gh)?)?;
    fs::write(
        &codex_usage_file,
        include_str!("../fixtures/codexbar/codex_usage_ok.json"),
    )?;
    fs::write(
        &codex_guard_file,
        include_str!("../fixtures/codexbar/codex_guard_ok.json"),
    )?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!("#!/bin/sh\ncat '{}'\n", herdr_file.display()),
    )?;
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\ncat > /dev/null\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\n",
            gh_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("codexbar"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ]; then cat '{}'; exit 0; fi\nif [ \"$1\" = \"guard\" ]; then cat '{}'; exit 0; fi\nexit 1\n",
            codex_usage_file.display(),
            codex_guard_file.display()
        ),
    )?;
    Ok(())
}

fn write_executable(path: &Path, content: &str) -> Result<(), Box<dyn Error>> {
    fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(dir)
        .args(args);
    command
}

fn git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let output = git_command(dir, args).output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

fn git_stdout(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = git_command(dir, args).output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn install_cached_initial_binary(cargo_bin: &Path, checkout: &Path) -> Result<(), Box<dyn Error>> {
    static INITIAL_BINARY: OnceLock<Result<Vec<u8>, String>> = OnceLock::new();
    let bytes = INITIAL_BINARY.get_or_init(|| {
        let build = || -> Result<Vec<u8>, Box<dyn Error>> {
            let seed_dir = env::temp_dir().join(format!(
                "supervisor-cli-self-update-seed-{}",
                std::process::id()
            ));
            if seed_dir.exists() {
                fs::remove_dir_all(&seed_dir)?;
            }
            write_crate(
                &seed_dir,
                "1.0.0",
                "println!(\"agent-supervisor 1.0.0-initial\");",
            )?;
            let output = Command::new(cargo_bin)
                .current_dir(&seed_dir)
                .env_remove("CARGO_TARGET_DIR")
                .args(["build", "--release", "--locked"])
                .output()?;
            if !output.status.success() {
                let _ = fs::remove_dir_all(&seed_dir);
                return Err(format!(
                    "initial build failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                )
                .into());
            }
            let built = seed_dir
                .join("target")
                .join("release")
                .join(format!("agent-supervisor{}", env::consts::EXE_SUFFIX));
            let bytes = fs::read(&built)?;
            let _ = fs::remove_dir_all(&seed_dir);
            Ok(bytes)
        };
        build().map_err(|err| err.to_string())
    });
    let bytes = bytes.as_ref().map_err(Clone::clone)?;
    let release_dir = checkout.join("target").join("release");
    fs::create_dir_all(&release_dir)?;
    let target_bin = release_dir.join(format!("agent-supervisor{}", env::consts::EXE_SUFFIX));
    fs::write(&target_bin, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&target_bin, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn write_crate(dir: &Path, version: &str, body: &str) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(dir.join("src"))?;
    fs::write(dir.join(".gitignore"), "/target\n")?;
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"agent-supervisor\"\nversion = \"{version}\"\nedition = \"2024\"\n"
        ),
    )?;
    fs::write(
        dir.join("Cargo.lock"),
        format!(
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"agent-supervisor\"\nversion = \"{version}\"\n"
        ),
    )?;
    fs::write(
        dir.join("src/main.rs"),
        format!("fn main() {{\n    {body}\n}}\n"),
    )?;
    Ok(())
}

#[test]
fn absent_setting_does_not_update_checkout_or_binary() -> Result<(), Box<dyn Error>> {
    let env = SelfUpdateCliEnv::new("absent")?;
    let before = env.checkout_head()?;
    let _remote = env.push_main("2.0.0", "println!(\"agent-supervisor 2.0.0-new\");")?;

    let report = env.run_pass_json()?;
    assert_eq!(report.self_update, None);
    assert_eq!(env.checkout_head()?, before);
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 1.0.0-initial"
    );

    let status = env.status_json()?;
    assert_eq!(status.get("self_update"), Some(&Value::Null));
    Ok(())
}

#[test]
fn enabled_self_update_checks_updates_rebuilds_and_reports_failures_in_pass_status_and_top()
-> Result<(), Box<dyn Error>> {
    let env = SelfUpdateCliEnv::new("lifecycle")?;
    env.enable_self_update()?;

    let validate = env.cli(&[
        "validate",
        "--config-dir",
        env.config_dir.to_str().ok_or("config dir")?,
    ])?;
    assert!(
        validate.status.success(),
        "validate failed: {}",
        String::from_utf8_lossy(&validate.stderr)
    );

    let after_v2 = verify_up_to_date_and_rebuild(&env)?;
    verify_dirty_and_non_main_skips(&env, &after_v2)?;
    verify_failed_rebuild_keeps_current_binary(&env, &after_v2)?;
    Ok(())
}

fn verify_up_to_date_and_rebuild(env: &SelfUpdateCliEnv) -> Result<String, Box<dyn Error>> {
    let up_to_date = env.run_pass_json()?;
    let update = up_to_date
        .self_update
        .as_ref()
        .ok_or("expected self_update report")?;
    assert_eq!(update.status, SelfUpdateStatus::UpToDate, "{update:?}");
    assert_eq!(
        env.status_json()?.pointer("/self_update/status"),
        Some(&json!("up_to_date"))
    );

    let after_v2 = env.push_main("2.0.0", "println!(\"agent-supervisor 2.0.0-rebuilt\");")?;
    let updated = env.run_pass_json()?;
    let update = updated
        .self_update
        .as_ref()
        .ok_or("expected self_update report")?;
    assert_eq!(update.status, SelfUpdateStatus::Updated, "{update:?}");
    assert_eq!(update.to_commit.as_deref(), Some(after_v2.as_str()));
    assert_eq!(env.checkout_head()?, after_v2);
    let installed_bin = env.installed_bin.canonicalize()?;
    let next = Command::new(&installed_bin).arg("--version").output()?;
    assert!(next.status.success());
    assert_eq!(
        String::from_utf8(next.stdout)?.trim(),
        "agent-supervisor 2.0.0-rebuilt"
    );
    assert_eq!(update.binary_path.as_deref(), installed_bin.to_str());
    let backup = installed_bin.with_added_extension("self-update-backup");
    let previous = Command::new(&backup).arg("--version").output()?;
    assert!(previous.status.success());
    assert_eq!(
        previous.stdout,
        Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .arg("--version")
            .output()?
            .stdout
    );
    fs::rename(backup, &installed_bin)?;
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 2.0.0-rebuilt"
    );
    assert_eq!(
        env.status_json()?.pointer("/self_update/status"),
        Some(&json!("updated"))
    );
    let observations_view = env.top_snapshot("observations")?;
    assert!(
        observations_view.contains("Self-update"),
        "expected self-update row in observations view: {observations_view}"
    );
    Ok(after_v2)
}

fn verify_dirty_and_non_main_skips(
    env: &SelfUpdateCliEnv,
    after_v2: &str,
) -> Result<(), Box<dyn Error>> {
    let _after_v3 = env.push_main("3.0.0", "println!(\"agent-supervisor 3.0.0\");")?;
    let dirty_file = env.checkout.join("dirty.txt");
    fs::write(&dirty_file, "uncommitted\n")?;
    let dirty_summary = env.run_pass_human()?;
    assert!(
        dirty_summary.contains("self_update: skipped (dirty_checkout)"),
        "{dirty_summary}"
    );
    assert!(
        dirty_summary.contains("keeping current binary"),
        "{dirty_summary}"
    );
    assert_eq!(env.checkout_head()?, after_v2);
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 2.0.0-rebuilt"
    );
    let dirty_status = env.status_json()?;
    assert_eq!(
        dirty_status.pointer("/self_update/status"),
        Some(&json!("skipped"))
    );
    assert_eq!(
        dirty_status.pointer("/self_update/reason"),
        Some(&json!("dirty_checkout"))
    );
    let dirty_top = env.top_snapshot("attention")?;
    assert!(dirty_top.contains("dirty_checkout"), "{dirty_top}");
    assert!(dirty_top.contains("Keeping current binary"), "{dirty_top}");
    fs::remove_file(&dirty_file)?;

    git(&env.checkout, &["checkout", "-b", "feature/branch"])?;
    let branch_report = env.run_pass_json()?;
    let update = branch_report
        .self_update
        .as_ref()
        .ok_or("expected self_update report")?;
    assert_eq!(update.status, SelfUpdateStatus::Skipped, "{update:?}");
    assert_eq!(update.reason.as_deref(), Some("not_on_main"));
    assert_eq!(update.branch.as_deref(), Some("feature/branch"));
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 2.0.0-rebuilt"
    );
    let branch_status = env.status_json()?;
    assert_eq!(
        branch_status.pointer("/self_update/reason"),
        Some(&json!("not_on_main"))
    );
    let branch_top = env.top_snapshot("attention")?;
    assert!(branch_top.contains("not_on_main"), "{branch_top}");
    assert!(branch_top.contains("feature/branch"), "{branch_top}");
    git(&env.checkout, &["checkout", "main"])?;
    Ok(())
}

fn verify_failed_rebuild_keeps_current_binary(
    env: &SelfUpdateCliEnv,
    after_v2: &str,
) -> Result<(), Box<dyn Error>> {
    let _broken = env.push_main("4.0.0", "compile_error!(\"intentional build failure\");")?;
    let failed_report = env.run_pass_json()?;
    let update = failed_report
        .self_update
        .as_ref()
        .ok_or("expected self_update report")?;
    assert_eq!(update.status, SelfUpdateStatus::Failed, "{update:?}");
    assert_eq!(update.reason.as_deref(), Some("rebuild_failed"));
    assert!(
        update
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("intentional build failure")),
        "{update:?}"
    );
    assert_eq!(env.checkout_head()?, after_v2);
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 2.0.0-rebuilt"
    );
    let failed_status = env.status_json()?;
    assert_eq!(
        failed_status.pointer("/self_update/status"),
        Some(&json!("failed"))
    );
    assert_eq!(
        failed_status.pointer("/self_update/reason"),
        Some(&json!("rebuild_failed"))
    );
    let failed_top = env.top_snapshot("attention")?;
    assert!(failed_top.contains("rebuild_failed"), "{failed_top}");
    assert!(
        failed_top.contains("Keeping current binary"),
        "{failed_top}"
    );
    Ok(())
}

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
    let mut command = Command::new(&env.installed_bin);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("AGENT_SUPERVISOR_") || name.starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    Ok(command
        .args(&args)
        .env("PATH", &env.path_env)
        .env("CARGO", cargo_bin)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()?)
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
