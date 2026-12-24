#![cfg(unix)]

use std::{
    error::Error,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_domain::ReportedTokenUsage;
use agent_supervisor_process::jcode::{
    AdapterRequest, AdapterStatus, ExperimentHarness, PINNED_JCODE_VERSION, run_claude_code,
    run_jcode, verify_jcode_version,
};

type TestResult = Result<(), Box<dyn Error>>;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agent-supervisor-jcode-proc-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_executable(path: &Path, script: &str) -> Result<(), Box<dyn Error>> {
    fs::write(path, script)?;
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

fn base_request(binary: PathBuf, worktree: PathBuf, home: PathBuf) -> AdapterRequest {
    AdapterRequest {
        binary,
        worktree,
        isolated_home: home,
        provider: "claude".to_owned(),
        model: "claude-sonnet-4-5".to_owned(),
        prompt: "Fix the failing unit test without pushing.".to_owned(),
        max_budget_usd: Some("1.50".to_owned()),
        resume_session_id: None,
        settings_path: None,
        allowed_env_vars: Vec::new(),
        timeout: Duration::from_secs(5),
        pinned_jcode_version: PINNED_JCODE_VERSION.to_owned(),
    }
}

#[test]
fn jcode_version_verification_handles_match_mismatch_and_missing_binary() -> TestResult {
    let dir = TempDir::new("version")?;

    let missing = verify_jcode_version(
        &dir.path().join("missing-jcode"),
        PINNED_JCODE_VERSION,
        Duration::from_secs(2),
    );
    assert!(!missing.available);
    assert!(!missing.matched);
    assert_eq!(missing.observed, None);

    let fake_ok = dir.path().join("jcode-ok");
    write_executable(
        &fake_ok,
        r#"#!/bin/sh
if [ "$1" = "version" ]; then
  printf '{"version":"v1.11.7-dev","semver":"1.11.7"}\n'
  exit 0
fi
exit 1
"#,
    )?;
    let matched = verify_jcode_version(&fake_ok, PINNED_JCODE_VERSION, Duration::from_secs(2));
    assert!(matched.available);
    assert!(matched.matched);
    assert_eq!(matched.observed.as_deref(), Some("1.11.7"));

    let fake_wrong = dir.path().join("jcode-wrong");
    write_executable(
        &fake_wrong,
        r#"#!/bin/sh
if [ "$1" = "version" ]; then
  printf '{"version":"v1.12.0","semver":"1.12.0"}\n'
  exit 0
fi
exit 1
"#,
    )?;
    let mismatch = verify_jcode_version(&fake_wrong, PINNED_JCODE_VERSION, Duration::from_secs(2));
    assert!(mismatch.available);
    assert!(!mismatch.matched);
    assert_eq!(mismatch.observed.as_deref(), Some("1.12.0"));
    Ok(())
}

#[test]
fn jcode_adapter_enforces_telemetry_opt_out_provider_pinning_resume_and_secret_isolation()
-> TestResult {
    let dir = TempDir::new("jcode-ok")?;
    let worktree = dir.path().join("wt");
    let home = dir.path().join("home");
    fs::create_dir_all(&worktree)?;
    fs::create_dir_all(&home)?;
    let log_file = dir.path().join("jcode.log");

    let fake_jcode = dir.path().join("jcode");
    write_executable(
        &fake_jcode,
        &format!(
            r#"#!/bin/sh
if [ "$1" = "version" ]; then
  printf '{{"semver":"1.11.7"}}\n'
  exit 0
fi
printf 'ARGS:%s\n' "$*" >> "{log}"
printf 'NO_TEL=%s DNT=%s AUTO_POKE=%s GH=%s WH=%s\n' \
  "$JCODE_NO_TELEMETRY" "$DO_NOT_TRACK" "$JCODE_RUN_AUTO_POKE" \
  "$GH_TOKEN" "$AGENT_SUPERVISOR_WEBHOOK_SECRET" >> "{log}"
printf '{{"session_id":"jc-sess-42","provider":"claude","model":"claude-sonnet-4-5","interventions":1,"usage":{{"input_tokens":120,"output_tokens":45,"cache_read_tokens":10}}}}\n'
"#,
            log = log_file.display()
        ),
    )?;

    let mut req = base_request(fake_jcode.clone(), worktree.clone(), home.clone());
    req.allowed_env_vars = vec![
        "GH_TOKEN".to_owned(),
        "AGENT_SUPERVISOR_WEBHOOK_SECRET".to_owned(),
    ];

    let first = run_jcode(&req);
    assert_eq!(first.harness, ExperimentHarness::Jcode);
    assert_eq!(first.status, AdapterStatus::Completed);
    assert_eq!(first.session.session_id.as_deref(), Some("jc-sess-42"));
    assert!(!first.session.resumed);
    assert!(first.session.correlated);
    assert!(first.safety.provider_verified);
    assert!(!first.safety.approval_bypass_detected);
    assert!(first.safety.telemetry_disabled);
    assert_eq!(first.interventions, 1);
    assert_eq!(
        first.token_usage,
        Some(ReportedTokenUsage {
            input_tokens: 120,
            output_tokens: 45,
            cache_read_tokens: Some(10),
            cache_write_tokens: None,
            total_tokens: None,
        })
    );

    let mut resume_req = base_request(fake_jcode, worktree, home);
    resume_req.resume_session_id = Some("jc-sess-42".to_owned());
    let resumed = run_jcode(&resume_req);
    assert_eq!(resumed.status, AdapterStatus::Completed);
    assert!(resumed.session.resumed);
    assert!(resumed.session.correlated);

    let log = fs::read_to_string(&log_file)?;
    assert!(log.contains("--no-update"));
    assert!(log.contains("--no-serverless"));
    assert!(log.contains("--no-selfdev"));
    assert!(log.contains("--socket"));
    assert!(log.contains("-p claude"));
    assert!(log.contains("-m claude-sonnet-4-5"));
    assert!(log.contains("--resume jc-sess-42"));
    assert!(log.contains("NO_TEL=1 DNT=1 AUTO_POKE=0 GH= WH="));
    Ok(())
}

#[test]
fn jcode_adapter_refuses_auto_provider_silent_drift_version_mismatch_and_timeout() -> TestResult {
    let dir = TempDir::new("jcode-refusals")?;
    let worktree = dir.path().join("wt");
    let home = dir.path().join("home");
    fs::create_dir_all(&worktree)?;
    fs::create_dir_all(&home)?;

    let fake_drift = dir.path().join("jcode-drift");
    write_executable(
        &fake_drift,
        r#"#!/bin/sh
if [ "$1" = "version" ]; then
  printf '{"semver":"1.11.7"}\n'
  exit 0
fi
printf '{"session_id":"jc-9","provider":"antigravity","model":"claude-sonnet-4-5"}\n'
"#,
    )?;

    let mut auto_request = base_request(fake_drift.clone(), worktree.clone(), home.clone());
    auto_request.provider = "auto".to_owned();
    let auto_outcome = run_jcode(&auto_request);
    assert_eq!(auto_outcome.status, AdapterStatus::RefusedUnsafePolicy);
    assert!(!auto_outcome.safety.provider_verified);

    let drift_request = base_request(fake_drift, worktree.clone(), home.clone());
    let drift_outcome = run_jcode(&drift_request);
    assert_eq!(drift_outcome.status, AdapterStatus::RefusedProviderDrift);
    assert!(!drift_outcome.safety.provider_verified);
    assert_eq!(
        drift_outcome.observed_provider.as_deref(),
        Some("antigravity")
    );
    assert_eq!(drift_outcome.token_usage, None);

    let fake_wrong_ver = dir.path().join("jcode-old");
    write_executable(
        &fake_wrong_ver,
        r#"#!/bin/sh
if [ "$1" = "version" ]; then
  printf '{"semver":"1.10.0"}\n'
  exit 0
fi
exit 99
"#,
    )?;
    let ver_outcome = run_jcode(&base_request(
        fake_wrong_ver,
        worktree.clone(),
        home.clone(),
    ));
    assert_eq!(ver_outcome.status, AdapterStatus::RefusedVersionMismatch);

    let fake_hang = dir.path().join("jcode-hang");
    write_executable(
        &fake_hang,
        r#"#!/bin/sh
if [ "$1" = "version" ]; then
  printf '{"semver":"1.11.7"}\n'
  exit 0
fi
sleep 10
"#,
    )?;
    let mut hang_request = base_request(fake_hang, worktree, home);
    hang_request.timeout = Duration::from_millis(120);
    let hang_outcome = run_jcode(&hang_request);
    assert_eq!(hang_outcome.status, AdapterStatus::CancelledTimeout);
    Ok(())
}

#[test]
fn claude_adapter_never_bypasses_approvals_preserves_unknown_tokens_and_correlates_resume()
-> TestResult {
    let dir = TempDir::new("claude-ok")?;
    let worktree = dir.path().join("wt");
    let home = dir.path().join("home");
    fs::create_dir_all(&worktree)?;
    fs::create_dir_all(&home)?;
    let log_file = dir.path().join("claude.log");

    let fake_claude = dir.path().join("claude");
    write_executable(
        &fake_claude,
        &format!(
            r#"#!/bin/sh
printf 'ARGS:%s\n' "$*" >> "{log}"
printf '{{"session_id":"cc-sess-7","model":"claude-sonnet-4-5","permission_denials":[{{"tool_name":"Bash"}}],"is_error":false}}\n'
"#,
            log = log_file.display()
        ),
    )?;

    let req = base_request(fake_claude.clone(), worktree.clone(), home.clone());
    let first = run_claude_code(&req);
    assert_eq!(first.harness, ExperimentHarness::ClaudeCode);
    assert_eq!(first.status, AdapterStatus::Completed);
    assert_eq!(first.session.session_id.as_deref(), Some("cc-sess-7"));
    assert!(first.session.correlated);
    assert!(first.safety.provider_verified);
    assert!(!first.safety.approval_bypass_detected);
    assert_eq!(first.interventions, 1);
    assert_eq!(first.token_usage, None);

    let mut mismatch_resume = base_request(fake_claude, worktree, home);
    mismatch_resume.resume_session_id = Some("cc-sess-other".to_owned());
    let resumed = run_claude_code(&mismatch_resume);
    assert!(resumed.session.resumed);
    assert!(!resumed.session.correlated);

    let log = fs::read_to_string(&log_file)?;
    assert!(!log.contains("dangerously-skip-permissions"));
    assert!(!log.contains("bypassPermissions"));
    assert!(log.contains("--permission-mode default"));
    assert!(log.contains("--model claude-sonnet-4-5"));
    assert!(log.contains("--max-budget-usd 1.50"));
    assert!(log.contains("--resume cc-sess-other"));
    Ok(())
}
