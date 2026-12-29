use std::{process::Command, time::Duration};

use agent_supervisor_config::{ReviewConfig, WorkflowForge};
use agent_supervisor_domain::CommitSha;
use agent_supervisor_process::command::execute_command;

use crate::{Result, Snapshot, Target};

pub(super) fn command(settings: &ReviewConfig, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("HOME", &settings.agent_home)
        .env("CODEX_HOME", settings.agent_home.join(".codex"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&settings.checkout);
    command.envs(std::env::var_os("PATH").map(|path| ("PATH", path)));
    command
}

pub(super) fn run_command(mut command: Command, timeout: Duration) -> Result<String> {
    let output = execute_command(&mut command, timeout).map_err(|e| e.to_string())?;
    if output.exit_code != Some(0) {
        return Err(format!("Coding/test command failed: {}", output.stderr));
    }
    Ok(output.stdout)
}

pub(super) fn git(settings: &ReviewConfig, timeout: Duration, args: &[&str]) -> Result<String> {
    let mut process = command(settings, "git");
    process.args(args);
    run_command(process, timeout).map(|s| s.trim().to_owned())
}

pub(super) fn validate_checkout(
    settings: &ReviewConfig,
    timeout: Duration,
    target: &Target,
) -> Result<()> {
    let checkout = settings
        .checkout
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let agent_home = settings
        .agent_home
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let engine_home = std::env::var_os("HOME")
        .and_then(|p| std::path::PathBuf::from(p).canonicalize().ok())
        .ok_or("Missing engine home")?;
    if [
        checkout.starts_with(&agent_home),
        agent_home.starts_with(&checkout),
        agent_home == engine_home,
    ]
    .into_iter()
    .any(std::convert::identity)
    {
        return Err("Coding home must be separate from engine home and checkout".into());
    }
    let origin = git(settings, timeout, &["remote", "get-url", "origin"])?;
    let host = match target.forge {
        WorkflowForge::Github => "github.com",
        WorkflowForge::Bitbucket => "bitbucket.org",
    };
    if ![
        format!("git@{host}:{}.git", target.repository),
        format!("https://{host}/{}.git", target.repository),
        format!("https://{host}/{}", target.repository),
    ]
    .contains(&origin)
    {
        return Err("Coding checkout origin mismatch".into());
    }
    Ok(())
}

pub(super) fn prepare_checkout(
    settings: &ReviewConfig,
    timeout: Duration,
    target: &Target,
    snapshot: &Snapshot,
) -> Result<()> {
    validate_checkout(settings, timeout, target)?;
    git(
        settings,
        timeout,
        &["check-ref-format", "--branch", &snapshot.branch],
    )?;
    if git(settings, timeout, &["symbolic-ref", "--short", "HEAD"])? != snapshot.branch
        || !git(settings, timeout, &["status", "--porcelain"])?.is_empty()
    {
        return Err("Coding checkout must be clean on the PR branch".into());
    }
    if git(settings, timeout, &["rev-parse", "HEAD"])? != snapshot.head.as_str() {
        git(
            settings,
            timeout,
            &[
                "fetch",
                "origin",
                &format!("refs/heads/{}", snapshot.branch),
            ],
        )?;
        if git(settings, timeout, &["rev-parse", "FETCH_HEAD"])? != snapshot.head.as_str() {
            return Err(
                "Remote head changed during fetch; re-verify on the next invocation".into(),
            );
        }
        git(settings, timeout, &["merge", "--ff-only", "FETCH_HEAD"])?;
    }
    Ok(())
}

pub(super) fn verify_clean_head(
    settings: &ReviewConfig,
    timeout: Duration,
    snapshot: &Snapshot,
) -> Result<()> {
    if git(settings, timeout, &["rev-parse", "HEAD"])? != snapshot.head.as_str()
        || !git(settings, timeout, &["status", "--porcelain"])?.is_empty()
    {
        return Err("Checkout must be clean at the evaluated PR head".into());
    }
    Ok(())
}

pub(super) fn run_tests_and_push(
    settings: &ReviewConfig,
    timeout: Duration,
    snapshot: &Snapshot,
    fixes_requested: bool,
    still_needs_fix: bool,
) -> Result<CommitSha> {
    let changed = !git(settings, timeout, &["status", "--porcelain"])?.is_empty();
    if changed && (!fixes_requested || still_needs_fix) {
        return Err("Unrequested or incomplete fix requires a human".into());
    }
    git(settings, timeout, &["add", "--all", "--", "."])?;
    let patch = git(settings, timeout, &["diff", "--cached", "--binary"])?;
    let status = git(settings, timeout, &["status", "--porcelain"])?;
    let mut test = settings.tests.iter();
    let program = test.next().ok_or("Missing test command")?;
    let mut process = command(settings, program);
    process.args(test);
    run_command(process, timeout)?;
    if git(settings, timeout, &["rev-parse", "HEAD"])? != snapshot.head.as_str() {
        return Err("Coding agent or tests changed HEAD; re-verify manually".into());
    }
    if git(settings, timeout, &["diff", "--cached", "--binary"])? != patch
        || git(settings, timeout, &["status", "--porcelain"])? != status
        || !git(settings, timeout, &["diff", "--binary"])?.is_empty()
    {
        return Err("Tests modified the evaluated checkout; human verification required".into());
    }
    if !patch.is_empty() {
        git(
            settings,
            timeout,
            &["commit", "-m", "fix: address pull request review"],
        )?;
        git(
            settings,
            timeout,
            &[
                "push",
                "origin",
                &format!("HEAD:refs/heads/{}", snapshot.branch),
            ],
        )?;
    }
    CommitSha::parse(git(settings, timeout, &["rev-parse", "HEAD"])?).map_err(|e| e.to_string())
}
