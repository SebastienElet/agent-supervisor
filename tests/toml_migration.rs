use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_runtime::run::sources::{RunSources, SourceOverrides};
use agent_supervisor_webhook::WEBHOOK_SECRET_ENV;

type TestResult = Result<(), Box<dyn Error>>;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "supervisor-toml-mig-{label}-{}-{}",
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

#[test]
fn legacy_sources_json_is_rejected_with_clear_migration_errors() -> TestResult {
    let tmp = TempDir::new("legacy-json")?;
    let cfg = tmp.0.join(".config/agent-supervisor");
    fs::create_dir_all(&cfg)?;
    let json_path = cfg.join("sources.json");
    fs::write(&json_path, r#"{"github_repos":["acme-corp/service"]}"#)?;

    let validate_out = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!validate_out.status.success());
    let validate_err = String::from_utf8(validate_out.stderr)?;
    assert!(
        validate_err.contains("legacy sources.json"),
        "{validate_err}"
    );
    assert!(
        validate_err.contains("agent-supervisor migrate"),
        "{validate_err}"
    );

    let default_run = run_bin(&["run", "--dry-run"], &tmp.0)?;
    assert!(!default_run.status.success());
    let default_err = String::from_utf8(default_run.stderr)?;
    assert!(default_err.contains("sources.json"), "{default_err}");
    assert!(default_err.contains("migrate"), "{default_err}");

    let explicit_run = run_bin(
        &[
            "run",
            "--dry-run",
            "--config",
            json_path.to_str().ok_or("path")?,
        ],
        &tmp.0,
    )?;
    assert!(!explicit_run.status.success());
    let explicit_err = String::from_utf8(explicit_run.stderr)?;
    assert!(explicit_err.contains("legacy JSON"), "{explicit_err}");
    assert!(explicit_err.contains("migrate"), "{explicit_err}");

    fs::write(
        cfg.join("sources.toml"),
        "github_repos = [\"acme-corp/service\"]\n",
    )?;
    let leftover = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!leftover.status.success());
    assert!(String::from_utf8(leftover.stderr)?.contains("sources.json"));
    Ok(())
}

#[cfg(unix)]
fn write_legacy_migration_fixture(cfg: &Path, secret_token: &str) -> TestResult {
    fs::create_dir_all(cfg.join("prompts"))?;
    fs::write(
        cfg.join("sources.json"),
        r#"{
  "github_repos": ["acme-corp/service"],
  "planning": {
    "repositories": {
      "acme-corp/service": { "policy": "trusted", "user": "work-bot" }
    }
  },
  "contexts": {
    "work": {
      "github": {
        "repos": ["acme-corp/service"],
        "bots": ["work-bot"]
      }
    }
  }
}"#,
    )?;
    fs::write(
        cfg.join("workflows.toml"),
        r#"version = 1
skills = ["implement"]

[global.defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo"]
"#,
    )?;
    fs::write(cfg.join("prompts/start.md"), "Implement {{repo}}.\n")?;
    fs::write(
        cfg.join("webhook-url"),
        "https://hooks.example.com/bot?token=query-secret\n",
    )?;
    fs::write(cfg.join("webhook-secret"), format!("{secret_token}\n"))?;
    set_mode(&cfg.join("webhook-secret"), 0o644)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn migrate_converts_legacy_json_workflows_and_webhook_files_safely() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new("migrate-full")?;
    let cfg = tmp.0.join("config");
    let secret_token = "migration-secret-value-never-printed";
    write_legacy_migration_fixture(&cfg, secret_token)?;

    let dry = run_bin(
        &[
            "migrate",
            "--dry-run",
            "--config-dir",
            cfg.to_str().ok_or("path")?,
        ],
        &tmp.0,
    )?;
    assert!(
        dry.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_stdout = String::from_utf8(dry.stdout)?;
    assert!(dry_stdout.contains("would write"), "{dry_stdout}");
    assert!(!dry_stdout.contains(secret_token));
    assert!(!dry_stdout.contains("query-secret"));
    assert!(!cfg.join("sources.toml").exists());
    assert!(cfg.join("sources.json").exists());
    assert_eq!(
        fs::metadata(cfg.join("webhook-secret"))?
            .permissions()
            .mode()
            & 0o777,
        0o644
    );

    let migrated = run_bin(
        &["migrate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(
        migrated.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&migrated.stderr)
    );
    let migrated_stdout = String::from_utf8(migrated.stdout)?;
    assert!(!migrated_stdout.contains(secret_token));
    assert!(!migrated_stdout.contains("query-secret"));
    assert!(cfg.join("sources.toml").exists());
    assert!(!cfg.join("sources.json").exists());
    assert!(cfg.join("sources.json.bak").exists());
    assert!(!cfg.join("webhook-url").exists());
    assert!(cfg.join("webhook-url.bak").exists());
    assert!(cfg.join("workflows.toml").exists());
    assert_eq!(
        fs::metadata(cfg.join("webhook-secret"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let loaded = RunSources::load(&SourceOverrides {
        config: Some(cfg.join("sources.toml")),
        ..SourceOverrides::default()
    })?;
    assert_eq!(loaded.github_repos, vec!["acme-corp/service".to_owned()]);
    assert_eq!(
        loaded.webhook.as_ref().and_then(|w| w.url.as_deref()),
        Some("https://hooks.example.com/bot?token=query-secret")
    );
    assert_eq!(
        loaded
            .webhook
            .as_ref()
            .and_then(|w| w.secret_file.as_deref()),
        Some(Path::new("webhook-secret"))
    );

    let valid = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(
        valid.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&valid.stderr)
    );

    let rerun = run_bin(
        &["migrate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(rerun.status.success());
    assert!(String::from_utf8(rerun.stdout)?.contains("already migrated"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn migrate_refuses_conflicts_existing_backups_and_symlinks() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("migrate-refusals")?;
    let conflict_dir = tmp.0.join("conflict");
    fs::create_dir_all(&conflict_dir)?;
    fs::write(conflict_dir.join("sources.toml"), "github_repos = []\n")?;
    fs::write(conflict_dir.join("sources.json"), "{}")?;
    let conflict = run_bin(
        &[
            "migrate",
            "--config-dir",
            conflict_dir.to_str().ok_or("path")?,
        ],
        &tmp.0,
    )?;
    assert!(!conflict.status.success());
    assert!(String::from_utf8(conflict.stderr)?.contains("already exists"));

    let backup_dir = tmp.0.join("backup-exists");
    fs::create_dir_all(&backup_dir)?;
    fs::write(
        backup_dir.join("sources.json"),
        r#"{"github_repos":["acme-corp/service"]}"#,
    )?;
    fs::write(backup_dir.join("sources.json.bak"), "old backup")?;
    let backup = run_bin(
        &[
            "migrate",
            "--config-dir",
            backup_dir.to_str().ok_or("path")?,
        ],
        &tmp.0,
    )?;
    assert!(!backup.status.success());
    assert!(String::from_utf8(backup.stderr)?.contains("backup file"));

    let sym_dir = tmp.0.join("symlink-src");
    fs::create_dir_all(&sym_dir)?;
    let external = tmp.0.join("external.json");
    fs::write(&external, r#"{"github_repos":["acme-corp/service"]}"#)?;
    symlink(&external, sym_dir.join("sources.json"))?;
    let sym = run_bin(
        &["migrate", "--config-dir", sym_dir.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!sym.status.success());
    assert!(String::from_utf8(sym.stderr)?.contains("symlink"));

    let url_only = tmp.0.join("url-only");
    fs::create_dir_all(&url_only)?;
    fs::write(
        url_only.join("sources.json"),
        r#"{"github_repos":["acme-corp/service"]}"#,
    )?;
    fs::write(
        url_only.join("webhook-url"),
        "https://hooks.example.com/ci\n",
    )?;
    let ok = run_bin(
        &["migrate", "--config-dir", url_only.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let loaded = RunSources::load(&SourceOverrides {
        config: Some(url_only.join("sources.toml")),
        ..SourceOverrides::default()
    })?;
    assert_eq!(
        loaded
            .webhook
            .as_ref()
            .and_then(|w| w.secret_env.as_deref()),
        Some(WEBHOOK_SECRET_ENV)
    );
    Ok(())
}
