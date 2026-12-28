use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

#[test]
fn help_lists_the_supervisor_commands() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("--help")
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = String::from_utf8(output.stdout)?;
    for command in ["route", "digest", "run", "validate"] {
        assert!(
            help.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "{command} is missing from help: {help}"
        );
    }
    for removed in ["migrate", "incidents"] {
        assert!(
            !help
                .lines()
                .any(|line| line.split_whitespace().next() == Some(removed)),
            "removed legacy `{removed}` subcommand still listed in help: {help}"
        );
    }
    Ok(())
}

#[test]
fn removed_legacy_subcommands_are_rejected() -> Result<(), Box<dyn Error>> {
    for removed in ["migrate", "incidents"] {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .arg(removed)
            .output()?;

        assert!(!output.status.success(), "{removed} should fail");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr)?;
        assert!(stderr.contains("unrecognized subcommand"), "{stderr}");
    }
    Ok(())
}

#[test]
fn validate_accepts_env_backed_webhook_and_self_update_alongside_archived_backups()
-> Result<(), Box<dyn Error>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "supervisor-cli-validate-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let cfg = root.join("config");
    fs::create_dir_all(&cfg)?;
    let _cleanup = TempDirGuard(root);

    fs::write(
        cfg.join("sources.toml.migrated-20261225-config"),
        "github_repos = []\n",
    )?;
    fs::write(
        cfg.join("config.toml"),
        r#"version = 1

[self_update]
enabled = true

[webhook]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["validate", "--config-dir", cfg.to_str().ok_or("path")?])
        .env_clear()
        .output()?;

    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)?.contains("valid"));
    Ok(())
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn run_help_exposes_dry_run_and_json_flags() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["run", "--help"])
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = String::from_utf8(output.stdout)?;
    for flag in ["--dry-run", "--json", "--repo", "--state-dir"] {
        assert!(
            help.contains(flag),
            "{flag} is missing from `run --help`: {help}"
        );
    }
    Ok(())
}

#[test]
fn version_reports_package_version_and_explicit_build_identity() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("--version")
        .env_clear()
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let version = String::from_utf8(output.stdout)?;
    assert!(version.contains(env!("CARGO_PKG_VERSION")), "{version}");
    assert!(version.contains("(build "), "{version}");
    Ok(())
}
