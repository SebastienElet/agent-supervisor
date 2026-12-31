use std::{error::Error, fs, path::Path};

use agent_supervisor_runtime::{
    doctor::{CheckStatus, probes::resolve_executable},
    setup::{
        LAUNCHD_PLIST_FILE, SYSTEMD_ACTIVATION_COMMAND, SYSTEMD_SERVICE_FILE, SYSTEMD_TIMER_FILE,
        SetupActionKind, SetupActionStatus, SetupOutcome,
    },
};

use crate::{
    cli_support::{assert_success_json, assert_success_utf8, bin_command, run_clean},
    temp::{TempDir, run_git},
    tools::{write_executable_in, write_fake_codexbar, write_fake_herdr},
};

fn controlled_path(bin_dir: &Path) -> Result<String, Box<dyn Error>> {
    let mut entries = vec![bin_dir.display().to_string()];
    if let Some(git_path) = resolve_executable("git")
        && let Some(parent) = git_path.parent()
        && parent != Path::new("/usr/bin")
        && parent != Path::new("/bin")
    {
        write_executable_in(
            bin_dir,
            "git",
            &format!("#!/bin/sh\nexec '{}' \"$@\"\n", git_path.display()),
        )?;
    }
    entries.push("/usr/bin".to_owned());
    entries.push("/bin".to_owned());
    Ok(entries.join(":"))
}

fn setup_healthy_fake_tools(root: &Path, bin_dir: &Path) -> Result<String, Box<dyn Error>> {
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
    controlled_path(bin_dir)
}

fn run_in_dir(
    args: &[&str],
    cwd: &Path,
    home: &Path,
    path_env: &str,
) -> Result<std::process::Output, Box<dyn Error>> {
    let mut cmd = bin_command();
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("HOME", home)
        .env("PATH", path_env);
    Ok(cmd.output()?)
}

fn init_github_repo(dir: &Path, remote: &str) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(dir)?;
    run_git(dir, &["init", "--quiet"])?;
    run_git(dir, &["remote", "add", "origin", remote])?;
    Ok(())
}

#[test]
fn fresh_automatic_setup_in_git_repo_writes_valid_config_and_runs_doctor()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-fresh-auto")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("config");
    let state_dir = tmp.join("state");
    let repo_dir = tmp.join("checkout-service");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    init_github_repo(&repo_dir, "git@github.com:acme-corp/service.git")?;
    let path_env = setup_healthy_fake_tools(tmp.path(), &bin_dir)?;

    let cfg_str = cfg_dir.to_str().ok_or("cfg path")?;
    let state_str = state_dir.to_str().ok_or("state path")?;

    let output = run_in_dir(
        &[
            "setup",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--json",
        ],
        &repo_dir,
        &home,
        &path_env,
    )?;
    let outcome: SetupOutcome = assert_success_json(&output, "setup auto --json")?;
    assert!(!outcome.dry_run);
    assert!(cfg_dir.join("config.toml").is_file());
    assert!(state_dir.is_dir());
    assert!(outcome.actions.iter().any(|action| {
        action.kind == SetupActionKind::WriteConfig && action.status == SetupActionStatus::Written
    }));

    let raw_toml = fs::read_to_string(cfg_dir.join("config.toml"))?;
    assert!(raw_toml.contains("acme-corp/service"), "{raw_toml}");
    assert!(raw_toml.contains("user = \"octocat\""), "{raw_toml}");

    let doctor = outcome.doctor.as_ref().ok_or("expected doctor report")?;
    assert!(
        doctor.ok,
        "unexpected doctor failures: {:#?}",
        doctor.checks
    );
    assert!(
        doctor
            .checks
            .iter()
            .any(|check| check.id == "config.file" && check.status == CheckStatus::Pass)
    );

    let validate_out = run_clean(
        &["validate", "--config-dir", cfg_str],
        &home,
        Some(&path_env),
    )?;
    let validated = assert_success_utf8(&validate_out, "validate after setup")?;
    assert!(validated.contains("valid"), "{validated}");
    Ok(())
}

#[test]
fn setup_is_idempotent_without_force_and_overwrites_with_force() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-idempotent")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("config");
    let state_dir = tmp.join("state");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    let path_env = setup_healthy_fake_tools(tmp.path(), &bin_dir)?;

    let cfg_str = cfg_dir.to_str().ok_or("cfg path")?;
    let state_str = state_dir.to_str().ok_or("state path")?;

    let first = run_clean(
        &[
            "setup",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--repo",
            "acme/first",
            "--no-doctor",
            "--json",
        ],
        &home,
        Some(&path_env),
    )?;
    let first_outcome: SetupOutcome = assert_success_json(&first, "first setup")?;
    assert!(first_outcome.doctor.is_none());
    assert!(fs::read_to_string(cfg_dir.join("config.toml"))?.contains("acme/first"));

    let second = run_clean(
        &[
            "setup",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--repo",
            "acme/second",
            "--no-doctor",
            "--json",
        ],
        &home,
        Some(&path_env),
    )?;
    let second_outcome: SetupOutcome = assert_success_json(&second, "idempotent setup")?;
    assert!(second_outcome.actions.iter().any(|action| {
        action.kind == SetupActionKind::WriteConfig && action.status == SetupActionStatus::Preserved
    }));
    let preserved_toml = fs::read_to_string(cfg_dir.join("config.toml"))?;
    assert!(preserved_toml.contains("acme/first"), "{preserved_toml}");
    assert!(!preserved_toml.contains("acme/second"), "{preserved_toml}");

    let forced = run_clean(
        &[
            "setup",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--repo",
            "acme/second",
            "--force",
            "--no-doctor",
            "--json",
        ],
        &home,
        Some(&path_env),
    )?;
    let forced_outcome: SetupOutcome = assert_success_json(&forced, "forced setup")?;
    assert!(forced_outcome.actions.iter().any(|action| {
        action.kind == SetupActionKind::WriteConfig && action.status == SetupActionStatus::Written
    }));
    let overwritten_toml = fs::read_to_string(cfg_dir.join("config.toml"))?;
    assert!(
        overwritten_toml.contains("acme/second"),
        "{overwritten_toml}"
    );
    assert!(
        !overwritten_toml.contains("acme/first"),
        "{overwritten_toml}"
    );
    Ok(())
}

#[test]
fn setup_rejects_existing_invalid_config_without_force_with_remediation()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-invalid-existing")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("config");
    let state_dir = tmp.join("state");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&cfg_dir)?;
    fs::write(cfg_dir.join("config.toml"), "version = 999\n")?;
    let path_env = setup_healthy_fake_tools(tmp.path(), &bin_dir)?;

    let cfg_str = cfg_dir.to_str().ok_or("cfg path")?;
    let state_str = state_dir.to_str().ok_or("state path")?;

    let output = run_clean(
        &[
            "setup",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--repo",
            "acme/service",
            "--no-doctor",
        ],
        &home,
        Some(&path_env),
    )?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("is invalid"), "{stderr}");
    assert!(stderr.contains("--force"), "{stderr}");
    assert!(
        !state_dir.exists(),
        "failed setup should not create state dir"
    );
    Ok(())
}

#[test]
fn setup_dry_run_writes_nothing_and_previews_config_in_human_and_json_modes()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-dry-run")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("config");
    let state_dir = tmp.join("state");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    let path_env = setup_healthy_fake_tools(tmp.path(), &bin_dir)?;

    let cfg_str = cfg_dir.to_str().ok_or("cfg path")?;
    let state_str = state_dir.to_str().ok_or("state path")?;

    let human = run_clean(
        &[
            "setup",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--repo",
            "acme/preview",
            "--dry-run",
        ],
        &home,
        Some(&path_env),
    )?;
    let rendered = assert_success_utf8(&human, "setup --dry-run human")?;
    assert!(rendered.contains("Setup dry run"), "{rendered}");
    assert!(rendered.contains("Planned config.toml"), "{rendered}");
    assert!(rendered.contains("acme/preview"), "{rendered}");
    assert!(!cfg_dir.exists());
    assert!(!state_dir.exists());

    let json_out = run_clean(
        &[
            "setup",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--repo",
            "acme/preview",
            "--dry-run",
            "--json",
        ],
        &home,
        Some(&path_env),
    )?;
    let outcome: SetupOutcome = assert_success_json(&json_out, "setup --dry-run --json")?;
    assert!(outcome.dry_run);
    assert!(outcome.doctor.is_none());
    assert!(outcome.config_toml.contains("acme/preview"));
    assert!(!cfg_dir.exists());
    assert!(!state_dir.exists());
    Ok(())
}

#[test]
fn setup_install_service_writes_platform_unit_to_service_dir_and_prints_activation_command()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-service")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("config");
    let state_dir = tmp.join("state");
    let service_dir = tmp.join("services");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    let path_env = setup_healthy_fake_tools(tmp.path(), &bin_dir)?;

    let cfg_str = cfg_dir.to_str().ok_or("cfg path")?;
    let state_str = state_dir.to_str().ok_or("state path")?;
    let service_str = service_dir.to_str().ok_or("service path")?;

    let output = run_clean(
        &[
            "setup",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--repo",
            "acme/service",
            "--install-service",
            "--service-dir",
            service_str,
            "--no-doctor",
        ],
        &home,
        Some(&path_env),
    )?;
    let rendered = assert_success_utf8(&output, "setup --install-service")?;
    assert!(
        !rendered.contains("Doctor verification:"),
        "expected --no-doctor to skip doctor output: {rendered}"
    );

    let bin_dir_str = bin_dir.to_str().ok_or("bin dir")?;
    #[cfg(target_os = "macos")]
    {
        let plist_path = service_dir.join(LAUNCHD_PLIST_FILE);
        assert!(
            plist_path.is_file(),
            "missing plist at {}",
            plist_path.display()
        );
        let plist = fs::read_to_string(&plist_path)?;
        assert!(plist.contains("com.agent-supervisor"), "{plist}");
        assert!(
            plist.contains(bin_dir_str),
            "PATH missing tool dir: {plist}"
        );
        assert!(
            rendered.contains("launchctl bootstrap gui/$(id -u)"),
            "{rendered}"
        );
        assert!(!home.join("Library/LaunchAgents").exists());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let service_path = service_dir.join(SYSTEMD_SERVICE_FILE);
        let timer_path = service_dir.join(SYSTEMD_TIMER_FILE);
        assert!(service_path.is_file());
        assert!(timer_path.is_file());
        let service = fs::read_to_string(&service_path)?;
        assert!(
            service.contains(bin_dir_str),
            "PATH missing tool dir: {service}"
        );
        assert!(rendered.contains(SYSTEMD_ACTIVATION_COMMAND), "{rendered}");
        assert!(!home.join(".config/systemd").exists());
    }
    let _ = (
        LAUNCHD_PLIST_FILE,
        SYSTEMD_ACTIVATION_COMMAND,
        SYSTEMD_SERVICE_FILE,
        SYSTEMD_TIMER_FILE,
    );
    Ok(())
}

#[test]
fn setup_rejects_git_worktree_config_dir_and_assigned_policy_without_user()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-failures")?;
    let home = tmp.join("home");
    let state_dir = tmp.join("state");
    let repo_dir = tmp.join("repo");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&bin_dir)?;
    init_github_repo(&repo_dir, "git@github.com:acme-corp/service.git")?;
    write_executable_in(&bin_dir, "gh", "#!/bin/sh\nexit 1\n")?;
    let path_env = controlled_path(&bin_dir)?;

    let bad_cfg_dir = repo_dir.join("nested-config");
    let state_str = state_dir.to_str().ok_or("state path")?;

    let git_cfg_out = run_clean(
        &[
            "setup",
            "--config-dir",
            bad_cfg_dir.to_str().ok_or("bad cfg")?,
            "--state-dir",
            state_str,
            "--repo",
            "acme-corp/service",
            "--no-doctor",
        ],
        &home,
        Some(&path_env),
    )?;
    assert!(!git_cfg_out.status.success());
    let git_stderr = String::from_utf8(git_cfg_out.stderr)?;
    assert!(git_stderr.contains("outside worktrees"), "{git_stderr}");
    assert!(!bad_cfg_dir.exists());

    let ok_cfg_dir = tmp.join("good-config");
    let missing_user_out = run_clean(
        &[
            "setup",
            "--config-dir",
            ok_cfg_dir.to_str().ok_or("ok cfg")?,
            "--state-dir",
            state_str,
            "--repo",
            "acme-corp/service",
            "--policy",
            "assigned",
            "--no-doctor",
        ],
        &home,
        Some(&path_env),
    )?;
    assert!(!missing_user_out.status.success());
    let user_stderr = String::from_utf8(missing_user_out.stderr)?;
    assert!(
        user_stderr.contains("requires a non-empty user"),
        "{user_stderr}"
    );
    assert!(!ok_cfg_dir.exists());
    Ok(())
}

#[test]
fn setup_returns_success_and_renders_doctor_failures_when_prereqs_are_missing()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-doctor-fail")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("config");
    let state_dir = tmp.join("state");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&bin_dir)?;
    write_executable_in(&bin_dir, "herdr", "#!/bin/sh\nexit 1\n")?;
    write_executable_in(&bin_dir, "gh", "#!/bin/sh\nexit 1\n")?;
    let path_env = controlled_path(&bin_dir)?;

    let output = run_clean(
        &[
            "setup",
            "--config-dir",
            cfg_dir.to_str().ok_or("cfg path")?,
            "--state-dir",
            state_dir.to_str().ok_or("state path")?,
            "--repo",
            "acme/service",
        ],
        &home,
        Some(&path_env),
    )?;
    let rendered = assert_success_utf8(&output, "setup with failing doctor prereqs")?;
    assert!(cfg_dir.join("config.toml").is_file());
    assert!(rendered.contains("Setup complete:"), "{rendered}");
    assert!(rendered.contains("Doctor verification:"), "{rendered}");
    assert!(rendered.contains("[FAIL] herdr:"), "{rendered}");
    assert!(rendered.contains("[FAIL] GitHub CLI (gh):"), "{rendered}");
    Ok(())
}

#[test]
fn setup_rejects_state_dir_pointing_to_existing_file_in_dry_run_and_live()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-state-file")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("config");
    let state_file = tmp.join("not-a-dir");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    fs::write(&state_file, "file-not-directory")?;
    let path_env = setup_healthy_fake_tools(tmp.path(), &bin_dir)?;

    let cfg_str = cfg_dir.to_str().ok_or("cfg path")?;
    let state_str = state_file.to_str().ok_or("state path")?;

    for extra_args in [vec!["--dry-run"], vec!["--no-doctor"]] {
        let mut args = vec![
            "setup",
            "--config-dir",
            cfg_str,
            "--state-dir",
            state_str,
            "--repo",
            "octo/demo",
        ];
        args.extend(extra_args);
        let output = run_clean(&args, &home, Some(&path_env))?;
        assert!(
            !output.status.success(),
            "expected failure for file state_dir"
        );
        let stderr = String::from_utf8(output.stderr)?;
        assert!(stderr.contains("not a directory"), "{stderr}");
        assert!(!cfg_dir.exists(), "config dir must not be created on error");
    }
    Ok(())
}

#[test]
fn setup_install_service_absolutizes_relative_paths() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-rel-service")?;
    let home = tmp.join("home");
    let work_dir = tmp.join("work");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&work_dir)?;
    let path_env = setup_healthy_fake_tools(tmp.path(), &bin_dir)?;

    let output = run_in_dir(
        &[
            "setup",
            "--config-dir",
            "./rel-cfg",
            "--state-dir",
            "./rel-state",
            "--repo",
            "octo/demo",
            "--install-service",
            "--service-dir",
            "./rel-svc",
            "--no-doctor",
        ],
        &work_dir,
        &home,
        &path_env,
    )?;
    let _ = assert_success_utf8(&output, "setup relative paths --install-service")?;

    let abs_work = fs::canonicalize(&work_dir)?;
    let abs_cfg = abs_work.join("rel-cfg/config.toml");
    let abs_state = abs_work.join("rel-state");
    #[cfg(target_os = "macos")]
    {
        let plist = fs::read_to_string(work_dir.join("rel-svc").join(LAUNCHD_PLIST_FILE))?;
        assert!(!plist.contains("./rel-"), "relative path leaked: {plist}");
        assert!(
            plist.contains(&abs_cfg.display().to_string()),
            "missing absolute config path in plist: {plist}"
        );
        assert!(
            plist.contains(&abs_state.display().to_string()),
            "missing absolute state path in plist: {plist}"
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        let unit = fs::read_to_string(work_dir.join("rel-svc").join(SYSTEMD_SERVICE_FILE))?;
        assert!(!unit.contains("./rel-"), "relative path leaked: {unit}");
        assert!(unit.contains(&abs_cfg.display().to_string()), "{unit}");
        assert!(unit.contains(&abs_state.display().to_string()), "{unit}");
    }
    Ok(())
}

#[test]
fn setup_and_embedded_doctor_agree_on_mixed_case_github_repo() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("setup-gh-case")?;
    let home = tmp.join("home");
    let cfg_dir = tmp.join("config");
    let state_dir = tmp.join("state");
    let repo_dir = tmp.join("demo");
    let bin_dir = tmp.join("bin");
    fs::create_dir_all(&home)?;
    init_github_repo(&repo_dir, "git@github.com:octo/demo.git")?;
    let path_env = setup_healthy_fake_tools(tmp.path(), &bin_dir)?;

    let output = run_in_dir(
        &[
            "setup",
            "--config-dir",
            cfg_dir.to_str().ok_or("cfg path")?,
            "--state-dir",
            state_dir.to_str().ok_or("state path")?,
            "--repo",
            "Octo/Demo",
            "--json",
        ],
        &repo_dir,
        &home,
        &path_env,
    )?;
    let outcome: SetupOutcome = assert_success_json(&output, "setup mixed-case repo")?;
    let doctor = outcome.doctor.as_ref().ok_or("expected doctor report")?;
    assert!(
        doctor.ok,
        "unexpected doctor failures: {:#?}",
        doctor.checks
    );
    assert!(
        doctor
            .checks
            .iter()
            .any(|check| check.id == "checkouts.default.Octo/Demo"
                && check.status == CheckStatus::Pass),
        "{:#?}",
        doctor.checks
    );
    Ok(())
}
