#[path = "stale_pr_worktree/fast_forward.rs"]
mod fast_forward;
#[path = "stale_pr_worktree/unalignable.rs"]
mod unalignable;

use std::path::PathBuf;

use super::{
    dispatch_support::{
        REPO,
        builders::{ci_pr_json, review_pr_json},
        harness::{dispatcher_with, run_pass_at},
        minute_ts,
    },
    worktree_prep_support::{
        RealGitHerdr, commit_file, dispatch_config_with_checkout,
        github_adapter_with_issues_and_prs, init_bare_remote_and_clone, issue_json, run_git,
        write_worktree_workflow_config,
    },
    *,
};

struct BehindWorktreeFixture {
    local: PathBuf,
    pusher: PathBuf,
    worktree: PathBuf,
    head_a: String,
}

fn setup_behind_worktree(h: &Harness) -> Result<BehindWorktreeFixture, Box<dyn std::error::Error>> {
    let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;
    run_git(&repo.pusher, &["checkout", "-b", "eng-42-workflow"])?;
    let head_a = commit_file(&repo.pusher, "a.txt", "commit A\n", "commit A")?;
    run_git(&repo.pusher, &["push", "-u", "origin", "eng-42-workflow"])?;
    run_git(
        &repo.local,
        &["fetch", "origin", "refs/heads/eng-42-workflow"],
    )?;
    let worktree = h.root.join("worktrees/eng-42-workflow");
    fs::create_dir_all(worktree.parent().ok_or("parent")?)?;
    run_git(
        &repo.local,
        &[
            "worktree",
            "add",
            "-b",
            "eng-42-workflow",
            &worktree.to_string_lossy(),
            &head_a,
        ],
    )?;
    Ok(BehindWorktreeFixture {
        local: repo.local,
        pusher: repo.pusher,
        worktree,
        head_a,
    })
}

fn run_baseline_and_active(
    h: &Harness,
    dispatcher: &WorkflowDispatcher<RealGitHerdr>,
    baseline_prs: serde_json::Value,
    active_issues: serde_json::Value,
    active_prs: serde_json::Value,
) -> Result<(agent_supervisor_runtime::run::RunReport, Source), Box<dyn std::error::Error>> {
    let baseline = Source(github_adapter_with_issues_and_prs(
        h,
        serde_json::json!([]),
        baseline_prs,
    )?);
    run_pass_at(
        h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline],
        dispatcher,
    )?;
    let active = Source(github_adapter_with_issues_and_prs(
        h,
        active_issues,
        active_prs,
    )?);
    let report = run_pass_at(
        h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&active],
        dispatcher,
    )?;
    Ok((report, active))
}
