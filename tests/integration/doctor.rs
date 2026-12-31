use std::{error::Error, fs, path::Path};

use agent_supervisor_runtime::doctor::{CheckStatus, DoctorCheck, DoctorReport};

use crate::{
    cli_support::{assert_success_json, assert_success_utf8, run_clean},
    temp::{TempDir, run_git, set_mode},
    tools::{prepended_path, write_executable_in, write_fake_codexbar, write_fake_herdr},
};

fn find_check<'a>(report: &'a DoctorReport, id: &str) -> Result<&'a DoctorCheck, Box<dyn Error>> {
    report
        .checks
        .iter()
        .find(|check| check.id == id)
        .ok_or_else(|| format!("missing check `{id}`").into())
}

fn setup_fake_bin_dir(root: &Path, bin_dir: &Path) -> Result<String, Box<dyn Error>> {
    fs::create_dir_all(bin_dir)?;
    write_fake_herdr(
        root,
        bin_dir,
        include_str!("../fixtures/herdr/snapshot_no_agents.json"),
    )?;
    write_fake_codexbar(
        root,
        bin_dir,
        include_str!("../fixtures/codexbar/codex_usage_ok.json"),
        include_str!("../fixtures/codexbar/codex_guard_ok.json"),
        None,
    )?;
    write_executable_in(
        bin_dir,
        "gh",
        "#!/bin/sh\nif [ \"$1\" = \"api\" ]; then\n  printf '{\"login\":\"octocat\"}\\n'\n  exit 0\nfi\nexit 1\n",
    )?;
    write_executable_in(bin_dir, "claude", "#!/bin/sh\necho 'claude 1.0.0'\n")?;
    write_executable_in(
        bin_dir,
        "agent-supervisor",
        "#!/bin/sh\necho 'agent-supervisor 0.5.0'\n",
    )?;
    Ok(prepended_path(bin_dir))
}

#[test]
fn doctor_json_and_human_output_succeed_when_prerequisites_are_healthy()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("doctor-healthy")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("cfg");
    let state_dir = tmp.join("state");
    let checkout_dir = tmp.join("checkout-service");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&cfg_dir)?;
    fs::create_dir_all(&state_dir)?;
    fs::create_dir_all(&checkout_dir)?;

    run_git(&checkout_dir, &["init", "--quiet"])?;
    run_git(
        &checkout_dir,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:acme-corp/service.git",
        ],
    )?;

    fs::write(
        cfg_dir.join("config.toml"),
        format!(
            r#"version = 1

[profiles.default]
harness = "claude"
provider_pool = "claude"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "{}"
"#,
            checkout_dir.display()
        ),
    )?;

    let path_env = setup_fake_bin_dir(tmp.path(), &bin_dir)?;
    let cfg_str = cfg_dir.to_str().ok_or("cfg path")?;
    let state_str = state_dir.to_str().ok_or("state path")?;

    let json_output = run_clean(
        &[
            "doctor",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--json",
        ],
        &home,
        Some(&path_env),
    )?;
    let report: DoctorReport = assert_success_json(&json_output, "doctor --json")?;
    assert!(report.ok, "unexpected failures: {:#?}", report.checks);
    assert_eq!(report.summary.failed, 0);
    assert_eq!(
        find_check(&report, "config.file")?.status,
        CheckStatus::Pass
    );
    assert_eq!(find_check(&report, "tools.git")?.status, CheckStatus::Pass);
    assert_eq!(
        find_check(&report, "tools.herdr")?.status,
        CheckStatus::Pass
    );
    assert_eq!(find_check(&report, "tools.gh")?.status, CheckStatus::Pass);
    assert_eq!(
        find_check(&report, "checkouts.work.acme-corp/service")?.status,
        CheckStatus::Pass
    );

    let human_output = run_clean(
        &["doctor", "--config-dir", cfg_str, "--state-dir", state_str],
        &home,
        Some(&path_env),
    )?;
    let rendered = assert_success_utf8(&human_output, "doctor human")?;
    assert!(rendered.contains("Environment\n"), "{rendered}");
    assert!(rendered.contains("Configuration\n"), "{rendered}");
    assert!(rendered.contains("[OK]"), "{rendered}");
    assert!(rendered.contains("Summary:"), "{rendered}");
    assert!(rendered.contains("0 failed"), "{rendered}");
    Ok(())
}

#[test]
fn doctor_fails_with_nonzero_exit_when_config_is_missing_and_supports_explicit_config_flag()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("doctor-missing-config")?;
    let home = tmp.join("home");
    let state_dir = tmp.join("state");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&state_dir)?;

    let path_env = setup_fake_bin_dir(tmp.path(), &bin_dir)?;
    let state_str = state_dir.to_str().ok_or("state path")?;

    let missing_output = run_clean(
        &["doctor", "--state-dir", state_str, "--json"],
        &home,
        Some(&path_env),
    )?;
    assert!(
        !missing_output.status.success(),
        "expected failure on missing config"
    );
    let report: DoctorReport = serde_json::from_slice(&missing_output.stdout)?;
    assert!(!report.ok);
    let config_check = find_check(&report, "config.file")?;
    assert_eq!(config_check.status, CheckStatus::Fail);
    assert_eq!(
        config_check.remediation.as_deref(),
        Some("Run 'agent-supervisor setup'")
    );

    let explicit_dir = tmp.join("explicit");
    fs::create_dir_all(&explicit_dir)?;
    let secret_file = explicit_dir.join("hook.secret");
    fs::write(&secret_file, "top-secret-value-never-print\n")?;
    #[cfg(unix)]
    set_mode(&secret_file, 0o600)?;

    let explicit_file = explicit_dir.join("custom.toml");
    fs::write(
        &explicit_file,
        r#"version = 1

[webhook]
url = "https://hooks.example.com/events"
secret_file = "hook.secret"

[profiles.default]
harness = "claude"
provider_pool = "claude"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;
    write_executable_in(&bin_dir, "curl", "#!/bin/sh\necho 'curl 8.7.1'\n")?;

    let explicit_output = run_clean(
        &[
            "doctor",
            "--config",
            explicit_file.to_str().ok_or("explicit path")?,
            "--state-dir",
            state_str,
            "--json",
        ],
        &home,
        Some(&path_env),
    )?;
    let explicit_report: DoctorReport =
        assert_success_json(&explicit_output, "doctor --config --json")?;
    assert!(
        explicit_report.ok,
        "unexpected failures: {:#?}",
        explicit_report.checks
    );
    assert_eq!(
        find_check(&explicit_report, "webhooks.default")?.status,
        CheckStatus::Pass
    );
    assert_eq!(
        find_check(&explicit_report, "tools.curl")?.status,
        CheckStatus::Pass
    );
    let raw_json = String::from_utf8(explicit_output.stdout)?;
    assert!(!raw_json.contains("top-secret-value-never-print"));
    Ok(())
}

#[test]
fn doctor_rejects_conflicting_config_and_config_dir_flags() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("doctor-conflict")?;
    let home = tmp.join("home");
    fs::create_dir_all(&home)?;

    let output = run_clean(
        &[
            "doctor",
            "--config-dir",
            "/tmp/dir",
            "--config",
            "/tmp/dir/config.toml",
        ],
        &home,
        None,
    )?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("cannot be used with"), "{stderr}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn doctor_config_dir_with_weak_secret_file_fails_webhooks_without_skipping_checks_or_leaking_secret()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("doctor-weak-secret")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("cfg");
    let state_dir = tmp.join("state");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&cfg_dir)?;
    fs::create_dir_all(&state_dir)?;

    let secret_value = "never-leak-this-weak-secret-token";
    let secret_file = cfg_dir.join("hook.secret");
    fs::write(&secret_file, format!("{secret_value}\n"))?;
    set_mode(&secret_file, 0o644)?;

    fs::write(
        cfg_dir.join("config.toml"),
        r#"version = 1

[webhook]
url = "https://hooks.example.com/events"
secret_file = "hook.secret"

[profiles.default]
harness = "claude"
provider_pool = "claude"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;

    let path_env = setup_fake_bin_dir(tmp.path(), &bin_dir)?;
    write_executable_in(&bin_dir, "curl", "#!/bin/sh\necho 'curl 8.7.1'\n")?;

    let output = run_clean(
        &[
            "doctor",
            "--config-dir",
            cfg_dir.to_str().ok_or("cfg path")?,
            "--state-dir",
            state_dir.to_str().ok_or("state path")?,
            "--json",
        ],
        &home,
        Some(&path_env),
    )?;
    assert!(!output.status.success());
    let raw_json = String::from_utf8(output.stdout)?;
    assert!(!raw_json.contains(secret_value));
    let report: DoctorReport = serde_json::from_str(&raw_json)?;
    assert!(!report.ok);
    assert_eq!(
        find_check(&report, "config.file")?.status,
        CheckStatus::Pass
    );
    assert_eq!(find_check(&report, "tools.gh")?.status, CheckStatus::Pass);
    assert_eq!(find_check(&report, "tools.curl")?.status, CheckStatus::Pass);
    let webhook = find_check(&report, "webhooks.default")?;
    assert_eq!(webhook.status, CheckStatus::Fail);
    assert!(
        webhook
            .remediation
            .as_deref()
            .is_some_and(|hint| hint.contains("0600")),
        "{webhook:?}"
    );
    Ok(())
}
