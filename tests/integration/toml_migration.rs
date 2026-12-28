use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_config::{Permission, WorkflowConfig, WorkflowForge};
use agent_supervisor_planning::RepositoryPolicy;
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
fn legacy_sources_toml_workflows_toml_and_sources_json_fail_with_migration_hint() -> TestResult {
    let tmp = TempDir::new("legacy-errors")?;
    let cfg = tmp.0.join(".config/agent-supervisor");
    fs::create_dir_all(&cfg)?;

    for legacy_file in ["sources.toml", "workflows.toml", "sources.json"] {
        let legacy_path = cfg.join(legacy_file);
        fs::write(&legacy_path, "")?;

        let validate_out = run_bin(
            &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
            &tmp.0,
        )?;
        assert!(!validate_out.status.success(), "{legacy_file} validate");
        let validate_err = String::from_utf8(validate_out.stderr)?;
        assert!(validate_err.contains(legacy_file), "{validate_err}");
        assert!(
            validate_err.contains("agent-supervisor migrate"),
            "{validate_err}"
        );

        let default_run = run_bin(&["run", "--dry-run"], &tmp.0)?;
        assert!(!default_run.status.success(), "{legacy_file} run");
        let default_err = String::from_utf8(default_run.stderr)?;
        assert!(default_err.contains(legacy_file), "{default_err}");
        assert!(
            default_err.contains("agent-supervisor migrate"),
            "{default_err}"
        );

        let default_tick = run_bin(&["tick", "--dry-run"], &tmp.0)?;
        assert!(!default_tick.status.success(), "{legacy_file} tick");
        let tick_err = String::from_utf8(default_tick.stderr)?;
        assert!(tick_err.contains("agent-supervisor migrate"), "{tick_err}");

        let explicit_run = run_bin(
            &[
                "run",
                "--dry-run",
                "--config",
                legacy_path.to_str().ok_or("path")?,
            ],
            &tmp.0,
        )?;
        assert!(!explicit_run.status.success(), "{legacy_file} explicit");
        let explicit_err = String::from_utf8(explicit_run.stderr)?;
        assert!(explicit_err.contains("migrate"), "{explicit_err}");

        let explain_out = run_bin(
            &[
                "explain",
                "--config-dir",
                cfg.to_str().ok_or("path")?,
                "--repo",
                "acme-corp/service",
                "--state-dir",
                tmp.0.join("state").to_str().ok_or("path")?,
            ],
            &tmp.0,
        )?;
        assert!(!explain_out.status.success(), "{legacy_file} explain");
        let explain_err = String::from_utf8(explain_out.stderr)?;
        assert!(
            explain_err.contains("agent-supervisor migrate"),
            "{explain_err}"
        );

        fs::remove_file(&legacy_path)?;
    }

    fs::write(
        cfg.join("config.toml"),
        "version = 1\n[contexts.default.repositories.\"acme-corp/service\"]\nforge = \"github\"\n",
    )?;
    fs::write(
        cfg.join("sources.toml"),
        "github_repos = [\"acme-corp/service\"]\n",
    )?;
    let leftover = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!leftover.status.success());
    assert!(String::from_utf8(leftover.stderr)?.contains("sources.toml"));
    Ok(())
}

#[cfg(unix)]
fn write_legacy_split_toml_fixture(cfg: &Path, secret_token: &str) -> TestResult {
    fs::create_dir_all(cfg.join("prompts"))?;
    let secret_path = cfg.join("work-webhook-secret");
    fs::write(&secret_path, format!("{secret_token}\n"))?;
    set_mode(&secret_path, 0o600)?;

    fs::write(
        cfg.join("sources.toml"),
        format!(
            r#"github_repos = ["acme-corp/service", "acme-corp/web"]

[planning.caps]
active_agents = 4
open_tasks = 20
active_per_repo = 2
new_starts_per_pass = 1

[planning.repositories."acme-corp/service"]
policy = "assigned"
user = "example-user"

[planning.repositories."acme-corp/web"]
policy = "trusted"
user = "example-user"
active_cap = 1

[dispatch]
config_dir = "{}"
context = "work"
bot = "work-bot"
completion_confirm_secs = 180

[dispatch.repositories]
"acme-corp/service" = "/srv/checkouts/service"

[contexts.work.github]
repos = ["acme-corp/service", "acme-corp/web"]
bots = ["work-bot"]
"#,
            cfg.display()
        ),
    )?;
    fs::write(
        cfg.join("workflows.toml"),
        r#"version = 1
skills = ["implement", "review"]

[global]
prohibited = ["merge"]
[global.caps]
active_agents = 3
open_tasks = 20
active_per_repo = 2
new_starts_per_pass = 1
[global.budget]
max_grok_bot_usage_percent = 95
[global.defaults]
workflows = ["ticket"]

[webhooks.default_bot]
url = "https://hooks.example.com/default-bot"
secret_file = "work-webhook-secret"

[contexts.work]
webhook = "default_bot"

[profiles.fast]
harness = "codex"
provider_pool = "codex"

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
profile = "fast"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo"]

[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/service"
bot = "work-bot"
[rules.config]
permissions = ["publish"]
[rules.config.steps.ticket.start]
priority = 90
"#,
    )?;
    fs::write(cfg.join("prompts/start.md"), "Implement {{repo}}.\n")?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn migrate_converts_split_sources_and_workflows_toml_into_equivalent_config_toml() -> TestResult {
    let tmp = TempDir::new("migrate-split")?;
    let cfg = tmp.0.join("config");
    let secret_token = "split-migration-secret-never-printed";
    write_legacy_split_toml_fixture(&cfg, secret_token)?;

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
    assert!(
        dry_stdout.contains("would back up sources.toml -> sources.toml.bak"),
        "{dry_stdout}"
    );
    assert!(
        dry_stdout.contains("would back up workflows.toml -> workflows.toml.bak"),
        "{dry_stdout}"
    );
    assert!(!dry_stdout.contains(secret_token));
    assert!(!cfg.join("config.toml").exists());
    assert!(cfg.join("sources.toml").exists());
    assert!(cfg.join("workflows.toml").exists());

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
    assert!(cfg.join("config.toml").exists());
    assert!(!cfg.join("sources.toml").exists());
    assert!(!cfg.join("workflows.toml").exists());
    assert!(cfg.join("sources.toml.bak").exists());
    assert!(cfg.join("workflows.toml.bak").exists());

    let valid = run_bin(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(
        valid.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&valid.stderr)
    );

    assert_migrated_split_config_equivalence(&cfg)?;

    let rerun = run_bin(
        &["migrate", "--config-dir", cfg.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(rerun.status.success());
    assert!(String::from_utf8(rerun.stdout)?.contains("already migrated"));
    Ok(())
}

#[cfg(unix)]
fn assert_migrated_split_config_equivalence(cfg: &Path) -> TestResult {
    let loaded_config = WorkflowConfig::load(cfg)?;
    assert_eq!(loaded_config.max_grok_bot_usage_percent(), Some(95.0));
    let resolved = loaded_config.resolve(
        "work",
        WorkflowForge::Github,
        "acme-corp/service",
        Some("work-bot"),
    )?;
    assert_eq!(resolved.caps.active_agents, 3);
    assert_eq!(resolved.caps.open_tasks, 20);
    assert_eq!(resolved.caps.active_per_repo, 2);
    assert_eq!(resolved.webhook.as_deref(), Some("default_bot"));
    assert_eq!(resolved.permissions, vec![Permission::Publish]);
    assert_eq!(
        resolved
            .workflows
            .get("ticket")
            .and_then(|w| w.steps.get("start"))
            .and_then(|s| s.priority),
        Some(90)
    );

    let sources = RunSources::load(&SourceOverrides {
        config: Some(cfg.join("config.toml")),
        ..SourceOverrides::default()
    })?;
    assert_eq!(
        sources.github_repos,
        vec!["acme-corp/service".to_owned(), "acme-corp/web".to_owned()]
    );
    let dispatch = sources.dispatch.as_ref().ok_or("expected dispatch")?;
    assert_eq!(dispatch.completion_confirm_secs.get(), 180);
    let service_id = agent_supervisor_domain::RepositoryId::parse("acme-corp/service")?;
    let service_entry = dispatch.entry(&service_id).ok_or("service dispatch")?;
    assert_eq!(service_entry.context, "work");
    assert_eq!(service_entry.bot.as_deref(), Some("work-bot"));
    assert_eq!(service_entry.checkout, Path::new("/srv/checkouts/service"));
    assert_eq!(
        sources
            .planning
            .repositories
            .get(&service_id)
            .map(|r| r.policy),
        Some(RepositoryPolicy::Assigned)
    );
    let web_id = agent_supervisor_domain::RepositoryId::parse("acme-corp/web")?;
    assert_eq!(
        sources
            .planning
            .repositories
            .get(&web_id)
            .and_then(|r| r.active_cap),
        Some(1)
    );
    Ok(())
}

#[cfg(unix)]
fn write_legacy_json_fixture(cfg: &Path, secret_token: &str) -> TestResult {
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
    write_legacy_json_fixture(&cfg, secret_token)?;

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
    assert!(!cfg.join("config.toml").exists());
    assert!(cfg.join("sources.json").exists());
    assert!(cfg.join("workflows.toml").exists());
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
    assert!(cfg.join("config.toml").exists());
    assert!(!cfg.join("sources.json").exists());
    assert!(cfg.join("sources.json.bak").exists());
    assert!(!cfg.join("workflows.toml").exists());
    assert!(cfg.join("workflows.toml.bak").exists());
    assert!(!cfg.join("webhook-url").exists());
    assert!(cfg.join("webhook-url.bak").exists());
    assert_eq!(
        fs::metadata(cfg.join("webhook-secret"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let loaded = RunSources::load(&SourceOverrides {
        config: Some(cfg.join("config.toml")),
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
    Ok(())
}

#[cfg(unix)]
#[test]
fn migrate_refuses_conflicts_existing_backups_duplicates_and_symlinks() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("migrate-refusals")?;
    let conflict_dir = tmp.0.join("conflict");
    fs::create_dir_all(&conflict_dir)?;
    fs::write(conflict_dir.join("config.toml"), "version = 1\n")?;
    fs::write(conflict_dir.join("sources.toml"), "github_repos = []\n")?;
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

    let both_dir = tmp.0.join("both-sources");
    fs::create_dir_all(&both_dir)?;
    fs::write(both_dir.join("sources.toml"), "github_repos = []\n")?;
    fs::write(both_dir.join("sources.json"), "{}")?;
    let both = run_bin(
        &["migrate", "--config-dir", both_dir.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!both.status.success());
    assert!(String::from_utf8(both.stderr)?.contains("both sources.toml and sources.json"));

    let backup_dir = tmp.0.join("backup-exists");
    fs::create_dir_all(&backup_dir)?;
    fs::write(
        backup_dir.join("sources.toml"),
        "github_repos = [\"acme-corp/service\"]\n",
    )?;
    fs::write(backup_dir.join("sources.toml.bak"), "old backup")?;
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
    let external = tmp.0.join("external.toml");
    fs::write(&external, "github_repos = [\"acme-corp/service\"]\n")?;
    symlink(&external, sym_dir.join("sources.toml"))?;
    let sym = run_bin(
        &["migrate", "--config-dir", sym_dir.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!sym.status.success());
    assert!(String::from_utf8(sym.stderr)?.contains("symlink"));

    let dup_dir = tmp.0.join("dup-contexts");
    fs::create_dir_all(&dup_dir)?;
    fs::write(
        dup_dir.join("sources.toml"),
        "[contexts.work.github]\nrepos = [\"acme-corp/service\"]\n[contexts.personal.github]\nrepos = [\"acme-corp/service\"]\n",
    )?;
    let dup = run_bin(
        &["migrate", "--config-dir", dup_dir.to_str().ok_or("path")?],
        &tmp.0,
    )?;
    assert!(!dup.status.success());
    assert!(String::from_utf8(dup.stderr)?.contains("multiple contexts"));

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
        config: Some(url_only.join("config.toml")),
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
