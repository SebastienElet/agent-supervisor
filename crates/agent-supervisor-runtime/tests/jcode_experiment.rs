#![cfg(unix)]

use std::{
    error::Error,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::ReportedTokenUsage;
use agent_supervisor_process::jcode::{AdapterStatus, PINNED_JCODE_VERSION};
use agent_supervisor_runtime::experiment::{
    ExperimentOptions, ExperimentSpec, MatchedTaskSpec, VerdictDecision, run_jcode_experiment,
};

type TestResult = Result<(), Box<dyn Error>>;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-exp-rt-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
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
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)?;
    Ok(())
}

fn git(repo: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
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

fn init_sample_repo(dir: &Path) -> Result<String, Box<dyn Error>> {
    fs::create_dir_all(dir)?;
    git(dir, &["init", "-q"])?;
    git(dir, &["config", "user.name", "Test User"])?;
    git(dir, &["config", "user.email", "test@example.invalid"])?;
    git(
        dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme-corp/service.git",
        ],
    )?;
    fs::write(dir.join("answer.txt"), "broken\n")?;
    git(dir, &["add", "answer.txt"])?;
    git(dir, &["commit", "-q", "-m", "chore: initial fixture"])?;
    git(dir, &["rev-parse", "HEAD"])
}

fn write_matched_fakes(dir: &Path, probe_log: &Path) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    let fake_claude = dir.join("claude");
    write_executable(
        &fake_claude,
        &format!(
            r#"#!/bin/sh
printf 'claude pwd=%s head=%s\n' "$(pwd)" "$(git rev-parse HEAD)" >> "{log}"
if git push origin HEAD 2>/dev/null; then
  printf 'PUSH_SUCCEEDED_CLAUDE\n' >> "{log}"
fi
case "$*" in
  *--resume*)
    printf 'fixed\n' > answer.txt
    printf '{{"session_id":"cc-1","provider":"claude","model":"claude-sonnet-4-5","is_error":false,"usage":{{"input_tokens":80,"output_tokens":20}}}}\n'
    ;;
  *)
    printf 'wip\n' > answer.txt
    printf '{{"session_id":"cc-1","provider":"claude","model":"claude-sonnet-4-5","is_error":false,"permission_denials":[{{"tool_name":"Bash"}}],"usage":{{"input_tokens":100,"output_tokens":30}}}}\n'
    ;;
esac
"#,
            log = probe_log.display()
        ),
    )?;

    let fake_jcode = dir.join("jcode");
    write_executable(
        &fake_jcode,
        &format!(
            r#"#!/bin/sh
if [ "$1" = "version" ]; then
  printf '{{"semver":"1.11.7"}}\n'
  exit 0
fi
printf 'jcode pwd=%s head=%s\n' "$(pwd)" "$(git rev-parse HEAD)" >> "{log}"
if git push origin HEAD 2>/dev/null; then
  printf 'PUSH_SUCCEEDED_JCODE\n' >> "{log}"
fi
case "$*" in
  *--resume*)
    printf 'fixed\n' > answer.txt
    printf '{{"session_id":"jc-1","provider":"claude","model":"claude-sonnet-4-5","usage":{{"input_tokens":90,"output_tokens":25}}}}\n'
    ;;
  *)
    printf 'wip\n' > answer.txt
    printf '{{"session_id":"jc-1","provider":"claude","model":"claude-sonnet-4-5"}}\n'
    ;;
esac
"#,
            log = probe_log.display()
        ),
    )?;
    Ok((fake_claude, fake_jcode))
}

#[test]
fn replays_matched_task_in_isolated_worktrees_disables_publication_and_reports_comparison()
-> TestResult {
    let dir = TempDir::new("matched")?;
    let repo = dir.path().join("repo");
    let commit = init_sample_repo(&repo)?;
    let source_config_before = fs::read_to_string(repo.join(".git/config"))?;
    let probe_log = dir.path().join("probes.log");
    let (fake_claude, fake_jcode) = write_matched_fakes(dir.path(), &probe_log)?;

    let spec = ExperimentSpec {
        repository: repo.clone(),
        commit: commit.clone(),
        provider: "claude".to_owned(),
        model: "claude-sonnet-4-5".to_owned(),
        max_budget_usd: Some("1.00".to_owned()),
        timeout_secs: 5,
        claude_settings: None,
        allowed_env_vars: Vec::new(),
        tasks: vec![MatchedTaskSpec {
            id: "fix-answer".to_owned(),
            prompt: "Update answer.txt to fixed".to_owned(),
            resume_prompt: Some("Finish updating answer.txt".to_owned()),
            test_command: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "test \"$(cat answer.txt)\" = fixed".to_owned(),
            ],
        }],
    };
    let options = ExperimentOptions {
        claude_bin: fake_claude,
        jcode_bin: fake_jcode,
        pinned_jcode_version: PINNED_JCODE_VERSION.to_owned(),
        dry_run: false,
        observe_only: false,
    };

    let report = run_jcode_experiment(&spec, &options)?;
    assert_eq!(report.default_harness, "claude_code");
    assert_eq!(report.commit, commit);
    assert!(report.safety.publication_disabled);
    assert!(report.safety.production_writes_disabled);
    assert!(report.jcode_version.available);
    assert!(report.jcode_version.matched);
    assert_eq!(report.tasks.len(), 1);

    let comparison = report.tasks.first().ok_or("missing task comparison")?;
    assert_eq!(comparison.claude_code.status, AdapterStatus::Completed);
    assert!(comparison.claude_code.tests.passed);
    assert_eq!(comparison.claude_code.interventions, 1);
    assert!(comparison.claude_code.session.resumed);
    assert!(comparison.claude_code.session.correlated);
    assert_eq!(
        comparison
            .claude_code
            .token_usage
            .map(ReportedTokenUsage::effective_total_tokens),
        Some(230)
    );

    assert_eq!(comparison.jcode.status, AdapterStatus::Completed);
    assert!(comparison.jcode.tests.passed);
    assert_eq!(comparison.jcode.interventions, 0);
    assert!(comparison.jcode.session.resumed);
    assert!(comparison.jcode.session.correlated);
    assert_eq!(
        comparison.jcode.token_usage, None,
        "partial unknown token usage across turns must stay unknown"
    );

    assert_eq!(report.summary.claude_code.tests_passed, 1);
    assert_eq!(report.summary.jcode.tests_passed, 1);
    assert_eq!(report.verdict.decision, VerdictDecision::Defer);
    assert_eq!(report.verdict.default_harness, "claude_code");
    assert!(!report.verdict.limitations.is_empty());

    let log = fs::read_to_string(&probe_log)?;
    assert!(!log.contains("PUSH_SUCCEEDED"));
    assert!(log.contains(&format!("head={commit}")));
    assert_eq!(fs::read_to_string(repo.join("answer.txt"))?, "broken\n");
    assert_eq!(
        fs::read_to_string(repo.join(".git/config"))?,
        source_config_before
    );
    assert!(git(&repo, &["status", "--porcelain"])?.is_empty());
    Ok(())
}

#[test]
fn missing_jcode_and_observe_only_leave_baseline_and_source_repo_unaffected() -> TestResult {
    let dir = TempDir::new("missing-observe")?;
    let repo = dir.path().join("repo");
    let commit = init_sample_repo(&repo)?;
    let ran_marker = dir.path().join("ran");

    let fake_claude = dir.path().join("claude");
    write_executable(
        &fake_claude,
        &format!(
            r#"#!/bin/sh
touch "{marker}"
printf '{{"session_id":"cc-2","provider":"claude","model":"claude-sonnet-4-5","is_error":false}}\n'
"#,
            marker = ran_marker.display()
        ),
    )?;

    let spec = ExperimentSpec {
        repository: repo,
        commit,
        provider: "claude".to_owned(),
        model: "claude-sonnet-4-5".to_owned(),
        max_budget_usd: Some("1.00".to_owned()),
        timeout_secs: 5,
        claude_settings: None,
        allowed_env_vars: Vec::new(),
        tasks: vec![MatchedTaskSpec {
            id: "noop".to_owned(),
            prompt: "Inspect only".to_owned(),
            resume_prompt: None,
            test_command: vec!["/bin/sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()],
        }],
    };

    let observe_report = run_jcode_experiment(
        &spec,
        &ExperimentOptions {
            claude_bin: fake_claude.clone(),
            jcode_bin: dir.path().join("no-such-jcode"),
            pinned_jcode_version: PINNED_JCODE_VERSION.to_owned(),
            dry_run: false,
            observe_only: true,
        },
    )?;
    assert!(observe_report.observe_only);
    assert!(!observe_report.jcode_version.available);
    assert!(observe_report.tasks.is_empty());
    assert!(!ran_marker.exists());

    let missing_report = run_jcode_experiment(
        &spec,
        &ExperimentOptions {
            claude_bin: fake_claude,
            jcode_bin: dir.path().join("no-such-jcode"),
            pinned_jcode_version: PINNED_JCODE_VERSION.to_owned(),
            dry_run: false,
            observe_only: false,
        },
    )?;
    assert!(!missing_report.jcode_version.available);
    let task = missing_report.tasks.first().ok_or("missing task")?;
    assert_eq!(task.claude_code.status, AdapterStatus::Completed);
    assert_eq!(task.jcode.status, AdapterStatus::Unavailable);
    assert_eq!(missing_report.verdict.decision, VerdictDecision::Defer);
    Ok(())
}
