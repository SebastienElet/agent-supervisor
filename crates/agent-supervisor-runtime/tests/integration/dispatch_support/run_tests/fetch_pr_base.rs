use std::fs;

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, RunPolicies, dispatch::WorkflowDispatcher, run_pass_with_planning,
};
use agent_supervisor_store::store::DecisionStatus;
use serde_json::{Value, json};

use super::{
    worktree_prep_support::{
        RealGitHerdr, commit_file, dispatch_config_with_checkout,
        github_adapter_with_issues_and_prs, init_bare_remote_and_clone, issue_json, run_git,
    },
    *,
};
use crate::dispatch::dispatch_support::{Harness, REPO, TestResult};

fn write_pr_resume_and_ticket_config(h: &mut Harness, new_starts_per_pass: usize) -> TestResult {
    fs::write(
        h.root.join("prompts/review.md"),
        "Review {{repo}} at {{pr.head}}",
    )?;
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
[workflows.ticket.steps.review]
on = ["review_requested"]
priority = 100
action = "agent"
prompt = "prompts/review.md"
skills = ["implement", "tdd"]
variables = ["repo", "pr.head"]
[workflows.ticket.steps.start]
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

fn review_pr(head_sha: &str) -> Value {
    json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": "DEMO-1 PR",
        "state": "open",
        "is_draft": false,
        "head_sha": head_sha,
        "author": "teammate",
        "requested_reviewers": ["work-bot"],
        "updated_at": "2026-12-15T14:00:00Z",
        "ci_runs": [],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": []
    })
}

fn assert_pr_base_case(already_local: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    write_pr_resume_and_ticket_config(&mut h, 2)?;
    let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;

    run_git(&repo.pusher, &["checkout", "-b", "demo-1-workflow"])?;
    let base_sha = commit_file(&repo.pusher, "demo.txt", "remote commit\n", "remote commit")?;
    run_git(&repo.pusher, &["push", "-u", "origin", "demo-1-workflow"])?;

    if already_local {
        run_git(
            &repo.local,
            &["fetch", "origin", "refs/heads/demo-1-workflow"],
        )?;
        assert!(
            run_git(
                &repo.local,
                &["cat-file", "-e", &format!("{base_sha}^{{commit}}")]
            )
            .is_ok()
        );
    } else {
        assert!(
            run_git(
                &repo.local,
                &["cat-file", "-e", &format!("{base_sha}^{{commit}}")]
            )
            .is_err()
        );
    }

    let worktrees_dir = h.root.join("worktrees");
    let commands = RealGitHerdr::new(worktrees_dir.clone(), "demo-1-workflow", &base_sha);
    "teammate".clone_into(&mut commands.state.borrow_mut().pr_author);
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config_with_checkout(&h, repo.local)?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };

    let baseline = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([]),
    )?);
    run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &dispatcher.commands,
        &[&baseline],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    let active = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([review_pr(&base_sha)]),
    )?);
    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&active],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    assert_eq!(
        report.sent_decisions.len(),
        1,
        "already_local={already_local}"
    );
    let created_wt = worktrees_dir.join("demo-1-workflow");
    assert_eq!(run_git(&created_wt, &["rev-parse", "HEAD"])?, base_sha);
    let create_idx = dispatcher
        .commands
        .call_index("herdr", |args| {
            args.get(..2)
                .is_some_and(|prefix| prefix == ["worktree", "create"])
                && args
                    .windows(2)
                    .any(|pair| pair == ["--base", base_sha.as_str()])
        })
        .ok_or("expected herdr worktree create --base <sha>")?;
    let fetch_idx = dispatcher
        .commands
        .call_index("git", |args| args.iter().any(|arg| arg == "fetch"));
    if already_local {
        assert!(fetch_idx.is_none());
    } else {
        assert!(fetch_idx.ok_or("expected git fetch")? < create_idx);
    }
    Ok(())
}

#[test]
fn pr_worktree_uses_local_base_without_fetch_and_fetches_missing_base_from_bare_remote()
-> TestResult {
    assert_pr_base_case(true)?;
    assert_pr_base_case(false)
}

fn count_git_fetches(commands: &RealGitHerdr) -> usize {
    commands
        .calls
        .borrow()
        .iter()
        .filter(|(p, args)| p == "git" && args.iter().any(|arg| arg == "fetch"))
        .count()
}

fn assert_missing_base_parked(h: &Harness, missing_sha: &str) -> TestResult {
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        state
            .planning()
            .executions
            .contains_key(&format!("{REPO}#2"))
    );
    let review = state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "review_requested")
        .ok_or("parked review decision")?;
    assert_eq!(review.status(), DecisionStatus::AwaitingHuman);
    let reason = review
        .transitions()
        .last()
        .and_then(|t| t.reason())
        .map(NonEmptyText::as_str)
        .ok_or("parking reason")?;
    assert!(reason.contains("missing worktree base commit") && reason.contains(missing_sha));
    Ok(())
}

#[test]
fn unavailable_pr_base_after_fetch_parks_without_create_dispatches_later_candidate_and_does_not_loop()
-> TestResult {
    let mut h = Harness::new(false)?;
    write_pr_resume_and_ticket_config(&mut h, 2)?;
    let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;

    run_git(&repo.pusher, &["checkout", "-b", "demo-1-workflow"])?;
    let _older = commit_file(&repo.pusher, "old.txt", "older\n", "older")?;
    run_git(&repo.pusher, &["push", "-u", "origin", "demo-1-workflow"])?;
    let missing_sha = commit_file(
        &repo.pusher,
        "unpushed.txt",
        "never pushed\n",
        "never pushed",
    )?;
    assert!(
        run_git(
            &repo.local,
            &["cat-file", "-e", &format!("{missing_sha}^{{commit}}")]
        )
        .is_err()
    );

    let commands = RealGitHerdr::new(h.root.join("worktrees"), "demo-1-workflow", &missing_sha);
    "teammate".clone_into(&mut commands.state.borrow_mut().pr_author);
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config_with_checkout(&h, repo.local)?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };

    let baseline = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([]),
    )?);
    run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &dispatcher.commands,
        &[&baseline],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    let active = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_json(&h, 2)?]),
        json!([review_pr(&missing_sha)]),
    )?);
    let pass1 = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&active],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(pass1.sent_decisions.len(), 1);
    assert!(
        dispatcher
            .commands
            .call_index("herdr", |args| {
                args.get(..2)
                    .is_some_and(|prefix| prefix == ["worktree", "create"])
                    && args
                        .windows(2)
                        .any(|pair| pair == ["--branch", "demo-1-workflow"])
            })
            .is_none()
    );
    let fetches_after_pass1 = count_git_fetches(&dispatcher.commands);
    assert!(fetches_after_pass1 >= 1);
    assert_missing_base_parked(&h, &missing_sha)?;

    let pass2 = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:04:00Z")?,
        &dispatcher.commands,
        &[&active],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(pass2.sent_decisions.is_empty());
    assert_eq!(count_git_fetches(&dispatcher.commands), fetches_after_pass1);
    Ok(())
}
