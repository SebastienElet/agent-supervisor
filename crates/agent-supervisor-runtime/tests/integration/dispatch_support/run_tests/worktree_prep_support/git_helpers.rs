use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use agent_supervisor_domain::{AdapterId, AdapterResult, RepositoryId};
use agent_supervisor_runtime::run::dispatch::DispatchConfig;
use serde_json::{Value, json};

use crate::dispatch::dispatch_support::{Harness, REPO, TestResult};

pub(in super::super) fn run_git(
    dir: &Path,
    args: &[&str],
) -> Result<String, Box<dyn std::error::Error>> {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let output = command
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-C"])
        .arg(dir)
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

pub(in super::super) fn init_repo(
    dir: &Path,
    origin: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(dir)?;
    run_git(dir, &["init", "-b", "main"])?;
    run_git(dir, &["config", "user.name", "Test User"])?;
    run_git(dir, &["config", "user.email", "test@example.com"])?;
    if let Some(origin) = origin {
        run_git(dir, &["remote", "add", "origin", origin])?;
    }
    commit_file(dir, "README.md", "initial\n", "initial")?;
    Ok(())
}

pub(in super::super) struct BareRemoteRepo {
    pub local: PathBuf,
    pub pusher: PathBuf,
}

pub(in super::super) fn init_bare_remote_and_clone(
    root: &Path,
    remote_url: &str,
) -> Result<BareRemoteRepo, Box<dyn std::error::Error>> {
    let bare = root.join("remote.git");
    fs::create_dir_all(&bare)?;
    run_git(&bare, &["init", "--bare", "-b", "main"])?;

    let pusher = root.join("pusher");
    init_repo(&pusher, Some(&bare.to_string_lossy()))?;
    run_git(&pusher, &["push", "-u", "origin", "main"])?;

    let local = root.join("local");
    run_git(
        root,
        &["clone", &bare.to_string_lossy(), &local.to_string_lossy()],
    )?;
    run_git(&local, &["config", "user.name", "Test User"])?;
    run_git(&local, &["config", "user.email", "test@example.com"])?;
    run_git(&local, &["remote", "set-url", "origin", remote_url])?;
    run_git(
        &local,
        &[
            "config",
            "--local",
            &format!("url.{}.insteadOf", bare.to_string_lossy()),
            remote_url,
        ],
    )?;

    Ok(BareRemoteRepo { local, pusher })
}

pub(in super::super) fn commit_file(
    repo: &Path,
    file: &str,
    content: &str,
    message: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    fs::write(repo.join(file), content)?;
    run_git(repo, &["add", file])?;
    run_git(repo, &["commit", "-m", message])?;
    run_git(repo, &["rev-parse", "HEAD"])
}

pub(in super::super) fn dispatch_config_with_checkout(
    h: &Harness,
    checkout: PathBuf,
) -> Result<DispatchConfig, Box<dyn std::error::Error>> {
    let mut config = h.config()?;
    config
        .repositories
        .get_mut(&RepositoryId::parse(REPO)?)
        .ok_or("repo config")?
        .checkout = checkout;
    Ok(config)
}

pub(in super::super) fn github_adapter_with_issues_and_prs(
    h: &Harness,
    issues: Value,
    prs: Value,
) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    *adapter_value.get_mut("tickets").ok_or("tickets")? = issues;
    *adapter_value.get_mut("pull_requests").ok_or("prs")? = prs;
    Ok(serde_json::from_value(adapter_value)?)
}

pub(in super::super) fn issue_json(
    h: &Harness,
    number: u64,
) -> Result<Value, Box<dyn std::error::Error>> {
    let adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?;
    let mut ticket = serde_json::to_value(adapter.tickets().first().ok_or("template ticket")?)?;
    *ticket.get_mut("id").ok_or("id")? = json!(format!("issue-{number}"));
    *ticket.get_mut("key").ok_or("key")? = json!(format!("{REPO}#{number}"));
    *ticket.get_mut("title").ok_or("title")? = json!(format!("Ticket #{number}"));
    Ok(ticket)
}

pub(in super::super) fn write_worktree_workflow_config(
    h: &mut Harness,
    new_starts_per_pass: usize,
    include_review: bool,
    include_fix_ci: bool,
) -> TestResult {
    let mut extra_steps = String::new();
    if include_fix_ci {
        fs::write(
            h.root.join("prompts/fix_ci.md"),
            "Fix CI on {{repo}} at {{pr.head}}",
        )?;
        extra_steps.push_str(
            r#"[workflows.ticket.steps.fix_ci]
on = ["ci_failed"]
priority = 90
action = "agent"
prompt = "prompts/fix_ci.md"
skills = ["implement", "tdd"]
variables = ["repo", "pr.head"]
"#,
        );
    }
    if include_review {
        fs::write(
            h.root.join("prompts/review.md"),
            "Review {{repo}} at {{pr.head}}",
        )?;
        extra_steps.push_str(
            r#"[workflows.ticket.steps.review]
on = ["review_requested"]
priority = 100
action = "agent"
prompt = "prompts/review.md"
skills = ["implement", "tdd"]
variables = ["repo", "pr.head"]
"#,
        );
    }
    fs::write(
        h.root.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement", "tdd"]
[caps]
active_agents = 3
open_tasks = 6
active_per_repo = 3
new_starts_per_pass = {new_starts_per_pass}
[defaults]
workflows = ["ticket"]
{extra_steps}[workflows.ticket.steps.start]
on = ["ticket_ready", "resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
[contexts.work]
bots = ["work-bot"]
[contexts.work.repositories."{REPO}"]
forge = "github"
"#
        ),
    )?;
    h.policy.caps.active_agents = 3;
    h.policy.caps.open_tasks = 6;
    h.policy.caps.active_per_repo = 3;
    h.policy.caps.new_starts_per_pass = new_starts_per_pass;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}
