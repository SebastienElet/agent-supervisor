use std::{ffi::OsString, path::PathBuf};

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_store::store::SqlitePragmas;

use super::{FakeProbe, TempWorkspace};
use crate::doctor::{
    CheckStatus, DoctorCheck, DoctorOptions, DoctorReport,
    probes::{GitCheckoutInfo, ProbeCommandOutput},
    run_doctor_with_probe,
};

fn find_check<'a>(report: &'a DoctorReport, id: &str) -> Result<&'a DoctorCheck, String> {
    report
        .checks
        .iter()
        .find(|check| check.id == id)
        .ok_or_else(|| format!("missing check `{id}`"))
}

#[test]
fn healthy_github_config_passes_all_required_checks() -> Result<(), String> {
    let ws = TempWorkspace::new("healthy-github")?;
    let checkout_path = PathBuf::from("/Users/test/code/service");
    let cfg_dir = ws.write_config(&format!(
        r#"version = 1

[profiles.default]
harness = "claude"
provider_pool = "claude"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "{}"
"#,
        checkout_path.display()
    ))?;

    let mut probe = FakeProbe::default();
    probe.register_real_config_dir(&cfg_dir);
    probe.dirs.insert(checkout_path.clone());
    probe.git_checkouts.insert(
        checkout_path.clone(),
        Ok(GitCheckoutInfo {
            root: checkout_path,
            origin_url: Some("git@github.com:acme-corp/service.git".to_owned()),
            forge: Some(WorkflowForge::Github),
            repository: Some("acme-corp/service".to_owned()),
        }),
    );
    probe.sqlite_result = Ok(Some(SqlitePragmas {
        journal_mode: "wal".to_owned(),
        synchronous: 2,
        foreign_keys: true,
        fullfsync: Some(true),
    }));

    let options = DoctorOptions {
        config_dir: Some(cfg_dir),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);
    assert!(report.ok, "unexpected failures: {:#?}", report.checks);
    assert_eq!(report.summary.failed, 0);
    assert_eq!(
        find_check(&report, "env.platform")?.status,
        CheckStatus::Pass
    );
    assert_eq!(
        find_check(&report, "config.file")?.status,
        CheckStatus::Pass
    );
    assert_eq!(
        find_check(&report, "storage.sqlite")?.status,
        CheckStatus::Pass
    );
    assert_eq!(find_check(&report, "tools.gh")?.status, CheckStatus::Pass);
    assert_eq!(find_check(&report, "tools.bkt")?.status, CheckStatus::Skip);
    assert_eq!(
        find_check(&report, "tools.linear")?.status,
        CheckStatus::Skip
    );
    assert_eq!(find_check(&report, "tools.curl")?.status, CheckStatus::Skip);
    assert_eq!(
        find_check(&report, "tools.cargo")?.status,
        CheckStatus::Skip
    );
    assert_eq!(
        find_check(&report, "tools.harness.claude")?.status,
        CheckStatus::Pass
    );
    assert_eq!(
        find_check(&report, "checkouts.work.acme-corp/service")?.status,
        CheckStatus::Pass
    );
    assert_eq!(
        find_check(&report, "webhooks.configured")?.status,
        CheckStatus::Skip
    );
    Ok(())
}

#[test]
fn missing_config_fails_with_setup_remediation_and_advisory_tool_checks() -> Result<(), String> {
    let mut probe = FakeProbe::default();
    probe.executables.remove("agent-supervisor");
    probe.executables.remove("codexbar");
    probe.executables.remove("gh");

    let options = DoctorOptions {
        config_dir: Some(PathBuf::from("/Users/test/.config/agent-supervisor")),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);

    assert!(!report.ok);
    assert_eq!(
        find_check(&report, "env.self_binary")?.status,
        CheckStatus::Warn
    );
    let config_file = find_check(&report, "config.file")?;
    assert_eq!(config_file.status, CheckStatus::Fail);
    assert_eq!(
        config_file.remediation.as_deref(),
        Some("Run 'agent-supervisor setup'")
    );
    assert_eq!(
        find_check(&report, "tools.codexbar")?.status,
        CheckStatus::Warn
    );
    assert_eq!(find_check(&report, "tools.gh")?.status, CheckStatus::Warn);
    Ok(())
}

#[test]
fn git_ancestor_config_dir_fails_trust_boundary() -> Result<(), String> {
    let mut probe = FakeProbe::default();
    let bad_dir = PathBuf::from("/Users/test/repo/cfg");
    probe.dirs.insert(bad_dir.clone());
    probe
        .files
        .insert(bad_dir.join("config.toml"), String::new());
    probe.git_ancestors.insert(bad_dir.clone());

    let options = DoctorOptions {
        config_dir: Some(bad_dir),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);
    assert!(!report.ok);
    assert_eq!(
        find_check(&report, "config.trust_boundary")?.status,
        CheckStatus::Fail
    );
    assert_eq!(
        find_check(&report, "config.file")?.status,
        CheckStatus::Skip
    );
    Ok(())
}

#[test]
fn partial_webhook_env_and_bad_secret_file_permissions_fail_without_leaking_secret()
-> Result<(), String> {
    let ws = TempWorkspace::new("webhooks")?;
    let cfg_dir = ws.write_config(
        r#"version = 1

[webhook]
url = "https://hooks.example.com/notify"
secret_file = "webhook.secret"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;

    let mut probe = FakeProbe::default();
    probe.register_real_config_dir(&cfg_dir);
    let secret_value = "super-sensitive-webhook-token-xyz";
    probe.env.insert(
        "AGENT_SUPERVISOR_WEBHOOK_SECRET".to_owned(),
        OsString::from(secret_value),
    );
    probe.secret_file_results.insert(
        PathBuf::from("webhook.secret"),
        Err(
            "webhook secret_file has permissions 0644; expected owner-only 0600 (or 0400)"
                .to_owned(),
        ),
    );

    let options = DoctorOptions {
        config_dir: Some(cfg_dir),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);
    assert!(!report.ok);
    assert_eq!(
        find_check(&report, "webhooks.env")?.status,
        CheckStatus::Fail
    );
    assert_eq!(
        find_check(&report, "webhooks.default")?.status,
        CheckStatus::Fail
    );
    assert_eq!(find_check(&report, "tools.curl")?.status, CheckStatus::Fail);

    let serialized = serde_json::to_string(&report).map_err(|err| err.to_string())?;
    assert!(!serialized.contains(secret_value));
    Ok(())
}

#[test]
fn checkout_remote_mismatch_fails_with_clear_summary() -> Result<(), String> {
    let ws = TempWorkspace::new("checkout-mismatch")?;
    let checkout_path = PathBuf::from("/Users/test/code/wrong");
    let cfg_dir = ws.write_config(&format!(
        r#"version = 1

[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "{}"
"#,
        checkout_path.display()
    ))?;

    let mut probe = FakeProbe::default();
    probe.register_real_config_dir(&cfg_dir);
    probe.dirs.insert(checkout_path.clone());
    probe.git_checkouts.insert(
        checkout_path.clone(),
        Ok(GitCheckoutInfo {
            root: checkout_path,
            origin_url: Some("git@github.com:other-org/other-repo.git".to_owned()),
            forge: Some(WorkflowForge::Github),
            repository: Some("other-org/other-repo".to_owned()),
        }),
    );

    let options = DoctorOptions {
        config_dir: Some(cfg_dir),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);
    assert!(!report.ok);
    let check = find_check(&report, "checkouts.work.acme-corp/service")?;
    assert_eq!(check.status, CheckStatus::Fail);
    assert!(check.summary.contains("other-org/other-repo"));
    assert!(check.summary.contains("acme-corp/service"));
    Ok(())
}

fn register_ok_cmd(probe: &mut FakeProbe, bin: &str, args: &[&str], stdout: &str) {
    probe.commands.insert(
        (
            bin.to_owned(),
            args.iter().map(|arg| (*arg).to_owned()).collect(),
        ),
        Ok(ProbeCommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }),
    );
}

#[test]
fn bitbucket_linear_self_update_and_measured_codexbar_requirements() -> Result<(), String> {
    let ws = TempWorkspace::new("multi-source")?;
    let cfg_dir = ws.write_config(
        r#"version = 1

[self_update]
enabled = true

[budget]
max_grok_bot_usage_percent = 80.0

[bitbucket]
discover = true
bkt_context = "work"

[linear]
team = "ENG"
workspace = "acme"

[profiles.coder]
harness = "codex"
provider_pool = "codex"
"#,
    )?;

    let mut probe = FakeProbe::default();
    probe.register_real_config_dir(&cfg_dir);
    for (name, path) in [
        ("bkt", "/opt/homebrew/bin/bkt"),
        ("linear", "/opt/homebrew/bin/linear"),
        ("codex", "/Users/test/.local/bin/codex"),
        ("cargo", "/Users/test/.cargo/bin/cargo"),
    ] {
        probe
            .executables
            .insert(name.to_owned(), PathBuf::from(path));
    }
    register_ok_cmd(
        &mut probe,
        "/opt/homebrew/bin/bkt",
        &["api", "/user", "--method", "GET", "--context", "work"],
        r#"{"username":"bb-user"}"#,
    );
    register_ok_cmd(
        &mut probe,
        "/opt/homebrew/bin/linear",
        &[
            "api",
            "{ viewer { id } }",
            "--no-input",
            "--workspace",
            "acme",
        ],
        r#"{"data":{"viewer":{"id":"usr_123"}}}"#,
    );
    register_ok_cmd(
        &mut probe,
        "/Users/test/.cargo/bin/cargo",
        &["--version"],
        "cargo 1.98.1\n",
    );

    let options = DoctorOptions {
        config_dir: Some(cfg_dir),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);
    assert!(report.ok, "unexpected failures: {:#?}", report.checks);
    assert_eq!(find_check(&report, "tools.bkt")?.status, CheckStatus::Pass);
    assert_eq!(
        find_check(&report, "tools.linear")?.status,
        CheckStatus::Pass
    );
    assert_eq!(
        find_check(&report, "tools.cargo")?.status,
        CheckStatus::Pass
    );
    assert_eq!(
        find_check(&report, "tools.codexbar")?.status,
        CheckStatus::Pass
    );
    assert_eq!(
        find_check(&report, "tools.harness.codex")?.status,
        CheckStatus::Pass
    );
    Ok(())
}

#[test]
fn scheduler_launchd_and_systemd_warn_when_path_misses_required_tool_dirs() -> Result<(), String> {
    let ws = TempWorkspace::new("scheduler")?;
    let cfg_dir = ws.write_config(
        r#"version = 1

[profiles.coder]
harness = "codex"
provider_pool = "codex"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;

    let mut probe = FakeProbe::default();
    probe.register_real_config_dir(&cfg_dir);
    probe.executables.insert(
        "codex".to_owned(),
        PathBuf::from("/Users/test/.local/bin/codex"),
    );

    let agents_dir = PathBuf::from("/Users/test/Library/LaunchAgents");
    let plist_path = agents_dir.join("com.example.agent-supervisor.plist");
    probe
        .dir_entries
        .insert(agents_dir, vec![plist_path.clone()]);
    probe.files.insert(
        PathBuf::from("/opt/homebrew/bin/agent-supervisor"),
        String::new(),
    );
    probe.files.insert(
        plist_path,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>ProgramArguments</key>
  <array><string>/opt/homebrew/bin/agent-supervisor</string><string>run</string></array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>/opt/homebrew/bin:/usr/bin:/bin</string></dict>
</dict></plist>"#
            .to_owned(),
    );

    let options = DoctorOptions {
        config_dir: Some(cfg_dir.clone()),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);
    assert!(report.ok, "scheduler warning must stay advisory");
    let sched = find_check(
        &report,
        "scheduler.launchd.com.example.agent-supervisor.plist",
    )?;
    assert_eq!(sched.status, CheckStatus::Warn);
    assert!(sched.summary.contains("/Users/test/.local/bin"));

    probe.os_name = "linux".to_owned();
    let unit_path = PathBuf::from("/Users/test/.config/systemd/user/agent-supervisor.service");
    probe.files.insert(
        unit_path,
        "[Service]\nEnvironment=PATH=%h/.local/bin:/opt/homebrew/bin:/usr/bin:/bin\nExecStart=/opt/homebrew/bin/agent-supervisor run\n"
            .to_owned(),
    );
    let linux_report = run_doctor_with_probe(&options, &probe);
    assert!(linux_report.ok);
    assert_eq!(
        find_check(&linux_report, "scheduler.systemd")?.status,
        CheckStatus::Pass
    );
    Ok(())
}

#[test]
fn unexpected_sqlite_pragmas_warn_and_sqlite_errors_fail() -> Result<(), String> {
    let ws = TempWorkspace::new("sqlite")?;
    let cfg_dir = ws.write_config(
        r#"version = 1

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;

    let mut probe = FakeProbe::default();
    probe.register_real_config_dir(&cfg_dir);
    probe.sqlite_result = Ok(Some(SqlitePragmas {
        journal_mode: "delete".to_owned(),
        synchronous: 1,
        foreign_keys: false,
        fullfsync: Some(false),
    }));

    let options = DoctorOptions {
        config_dir: Some(cfg_dir.clone()),
        ..DoctorOptions::default()
    };
    let warn_report = run_doctor_with_probe(&options, &probe);
    assert!(warn_report.ok);
    assert_eq!(
        find_check(&warn_report, "storage.sqlite")?.status,
        CheckStatus::Warn
    );

    probe.sqlite_result = Err("database disk image is malformed".to_owned());
    let fail_report = run_doctor_with_probe(&options, &probe);
    assert!(!fail_report.ok);
    assert_eq!(
        find_check(&fail_report, "storage.sqlite")?.status,
        CheckStatus::Fail
    );
    Ok(())
}
