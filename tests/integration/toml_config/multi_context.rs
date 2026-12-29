use std::fs;
#[cfg(unix)]
use std::path::Path;

use crate::temp::TempDir;
#[cfg(unix)]
use crate::temp::set_mode;

#[cfg(unix)]
use super::assert_validate_rejects;
use super::{TestResult, run_validate};

#[test]
fn validate_checks_multi_context_dispatch_uniqueness_and_checkout_paths() -> TestResult {
    let tmp = TempDir::new("toml-cfg-validate-multi-context")?;
    let cfg = tmp.join("config");
    fs::create_dir_all(cfg.join("prompts"))?;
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
    let ok = run_validate(&cfg, tmp.path())?;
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
    let dup = run_validate(&cfg, tmp.path())?;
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
    let rel = run_validate(&cfg, tmp.path())?;
    assert!(!rel.status.success());
    let rel_err = String::from_utf8(rel.stderr)?;
    assert!(rel_err.contains("checkout"), "{rel_err}");
    Ok(())
}

#[cfg(unix)]
fn multi_context_dispatch_toml(work_checkout: &Path, personal_checkout: &Path) -> String {
    format!(
        r#"version = 1
[dispatch]
completion_confirm_secs = 60
[defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
variables = ["repo"]
[webhooks.work_bot]
url = "https://hooks.example.com/work"
secret_file = "work-secret"
[webhooks.personal_bot]
url = "https://hooks.example.com/personal"
secret_file = "personal-secret"
[contexts.work]
webhook = "work_bot"
[contexts.work.repositories."acme/service"]
forge = "github"
checkout = "{}"
policy = "trusted"
user = "work-bot"
[contexts.personal]
webhook = "personal_bot"
[contexts.personal.repositories."me/tool"]
forge = "github"
checkout = "{}"
policy = "trusted"
user = "me"
"#,
        work_checkout.display(),
        personal_checkout.display(),
    )
}

#[cfg(unix)]
#[test]
fn validate_checks_active_context_destinations_secret_files_and_repo_conflicts() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("toml-cfg-validate-context-webhooks")?;
    let cfg = tmp.join("config");
    let checkout_work = tmp.join("checkouts/work");
    let checkout_personal = tmp.join("checkouts/personal");
    fs::create_dir_all(cfg.join("prompts"))?;
    fs::create_dir_all(&checkout_work)?;
    fs::create_dir_all(&checkout_personal)?;
    fs::write(cfg.join("prompts/start.md"), "Work on {{repo}}.\n")?;

    let work_secret = "super-secret-work-token-228";
    let personal_secret = "super-secret-personal-token-228";
    let secrets = [work_secret, personal_secret];
    let work_secret_path = cfg.join("work-secret");
    let personal_secret_path = cfg.join("personal-secret");
    fs::write(&work_secret_path, format!("{work_secret}\n"))?;
    fs::write(&personal_secret_path, format!("{personal_secret}\n"))?;
    set_mode(&work_secret_path, 0o600)?;
    set_mode(&personal_secret_path, 0o400)?;

    let valid_toml = multi_context_dispatch_toml(&checkout_work, &checkout_personal);
    fs::write(cfg.join("config.toml"), &valid_toml)?;

    let ok = run_validate(&cfg, tmp.path())?;
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let ok_stdout = String::from_utf8(ok.stdout)?;
    assert!(!ok_stdout.contains(work_secret));
    assert!(!ok_stdout.contains(personal_secret));

    fs::write(
        cfg.join("config.toml"),
        valid_toml.replace("webhook = \"work_bot\"", "webhook = \"unknown_bot\""),
    )?;
    assert_validate_rejects(&cfg, tmp.path(), &["unknown webhook destination"], &secrets)?;

    fs::write(
        cfg.join("config.toml"),
        valid_toml.replace(
            "[contexts.personal.repositories.\"me/tool\"]",
            "[contexts.personal.repositories.\"acme/service\"]",
        ),
    )?;
    assert_validate_rejects(
        &cfg,
        tmp.path(),
        &["duplicate repository identity", "work", "personal"],
        &secrets,
    )?;

    fs::write(cfg.join("config.toml"), &valid_toml)?;
    set_mode(&personal_secret_path, 0o644)?;
    assert_validate_rejects(&cfg, tmp.path(), &["0600"], &secrets)?;

    set_mode(&personal_secret_path, 0o400)?;
    let link = cfg.join("personal-secret-link");
    symlink(&personal_secret_path, &link)?;
    fs::write(
        cfg.join("config.toml"),
        valid_toml.replace(
            "secret_file = \"personal-secret\"",
            "secret_file = \"personal-secret-link\"",
        ),
    )?;
    assert_validate_rejects(&cfg, tmp.path(), &["symlink"], &secrets)?;

    fs::write(
        cfg.join("config.toml"),
        valid_toml.replace(
            "secret_file = \"personal-secret\"",
            "secret_file = \"missing-secret\"",
        ),
    )?;
    assert_validate_rejects(&cfg, tmp.path(), &["missing-secret"], &secrets)
}
