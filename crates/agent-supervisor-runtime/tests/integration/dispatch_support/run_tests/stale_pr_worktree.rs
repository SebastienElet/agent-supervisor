use std::fs;
use std::path::PathBuf;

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

fn write_ci_review_and_start_config(h: &mut Harness, new_starts_per_pass: usize) -> TestResult {
    fs::write(
        h.root.join("prompts/fix_ci.md"),
        "Fix CI on {{repo}} at {{pr.head}}",
    )?;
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
[workflows.ticket.steps.fix_ci]
on = ["ci_failed"]
priority = 90
action = "agent"
prompt = "prompts/fix_ci.md"
skills = ["implement", "tdd"]
variables = ["repo", "pr.head"]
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

fn ci_pr_json(head_sha: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": "PR with failing CI",
        "state": "open",
        "is_draft": false,
        "head_sha": head_sha,
        "author": "work-bot",
        "updated_at": "2026-12-15T14:00:00Z",
        "ci_runs": [{
            "id": "10",
            "name": "test",
            "attempt": 1,
            "status": status,
            "conclusion": conclusion,
            "updated_at": null
        }],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": []
    })
}

fn review_pr_json(head_sha: &str) -> Value {
    json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": "PR awaiting review",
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

fn assert_clean_behind_case(is_review: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    write_ci_review_and_start_config(&mut h, 1)?;
    let fixture = setup_behind_worktree(&h)?;
    assert_eq!(
        run_git(&fixture.worktree, &["rev-parse", "HEAD"])?,
        fixture.head_a
    );

    let head_b = commit_file(&fixture.pusher, "b.txt", "commit B\n", "commit B")?;
    run_git(&fixture.pusher, &["push", "origin", "eng-42-workflow"])?;

    let commands = RealGitHerdr::new(h.root.join("worktrees"), "eng-42-workflow", &head_b);
    if is_review {
        "teammate".clone_into(&mut commands.state.borrow_mut().pr_author);
    }
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config_with_checkout(&h, fixture.local)?,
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
        if is_review {
            json!([])
        } else {
            json!([ci_pr_json(&head_b, "in_progress", None)])
        },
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
        if is_review {
            json!([review_pr_json(&head_b)])
        } else {
            json!([ci_pr_json(&head_b, "completed", Some("failure"))])
        },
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

    assert_eq!(report.sent_decisions.len(), 1, "is_review={is_review}");
    assert_eq!(run_git(&fixture.worktree, &["rev-parse", "HEAD"])?, head_b);
    let fetch_idx = dispatcher
        .commands
        .call_index("git", |args| args.iter().any(|arg| arg == "fetch"))
        .ok_or("expected git fetch")?;
    let merge_idx = dispatcher
        .commands
        .call_index("git", |args| {
            args.windows(2).any(|pair| pair == ["merge", "--ff-only"])
        })
        .ok_or("expected git merge --ff-only")?;
    let open_idx = dispatcher
        .commands
        .call_index("herdr", |args| {
            args.get(..2)
                .is_some_and(|prefix| prefix == ["worktree", "open"])
        })
        .ok_or("expected herdr worktree open")?;
    assert!(fetch_idx < merge_idx && merge_idx < open_idx);
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["agent", "prompt"]),
        1
    );
    Ok(())
}

#[test]
fn clean_behind_worktree_is_fast_forwarded_and_dispatched_for_ci_fix_and_review() -> TestResult {
    assert_clean_behind_case(false)?;
    assert_clean_behind_case(true)
}

fn assert_ci_parked_for_unaligned_checkout(h: &Harness) -> TestResult {
    let state1 = h.store.load_state()?.ok_or("state")?;
    assert!(state1.planning().ci_attempts.is_empty());
    let ci_decision = state1
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "ci_failure")
        .ok_or("ci decision")?;
    assert_eq!(ci_decision.status(), DecisionStatus::AwaitingHuman);
    let reason = ci_decision
        .transitions()
        .last()
        .and_then(|t| t.reason())
        .map(NonEmptyText::as_str)
        .ok_or("reason")?;
    assert!(reason.contains("unaligned PR checkout"), "{reason}");
    Ok(())
}

fn assert_unalignable_worktree_case(dirty: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    write_ci_review_and_start_config(&mut h, 1)?;
    let fixture = setup_behind_worktree(&h)?;
    let preserved_head = if dirty {
        fs::write(fixture.worktree.join("wip.txt"), "uncommitted work\n")?;
        fixture.head_a.clone()
    } else {
        commit_file(
            &fixture.worktree,
            "local.txt",
            "local diverge\n",
            "local diverge",
        )?
    };
    let head_b = commit_file(&fixture.pusher, "b.txt", "commit B\n", "commit B")?;
    run_git(&fixture.pusher, &["push", "origin", "eng-42-workflow"])?;

    let dispatcher = WorkflowDispatcher {
        config: dispatch_config_with_checkout(&h, fixture.local)?,
        commands: RealGitHerdr::new(h.root.join("worktrees"), "eng-42-workflow", &head_b),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let baseline = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([ci_pr_json(&head_b, "in_progress", None)]),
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
        json!([issue_json(&h, 12)?]),
        json!([ci_pr_json(&head_b, "completed", Some("failure"))]),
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
    assert!(pass1.sent_decisions.is_empty(), "dirty={dirty}");
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "open"]),
        0
    );
    assert!(dispatcher.commands.state.borrow().workspaces.is_empty());
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["agent", "prompt"]),
        0
    );
    assert_eq!(
        run_git(&fixture.worktree, &["rev-parse", "HEAD"])?,
        preserved_head
    );
    if dirty {
        assert_eq!(
            fs::read_to_string(fixture.worktree.join("wip.txt"))?,
            "uncommitted work\n"
        );
    }
    assert_ci_parked_for_unaligned_checkout(&h)?;

    let pass2 = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:04:00Z")?,
        &dispatcher.commands,
        &[&active],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(pass2.sent_decisions.len(), 1, "dirty={dirty}");
    let state2 = h.store.load_state()?.ok_or("state")?;
    assert!(
        state2
            .planning()
            .executions
            .contains_key(&format!("{REPO}#12"))
    );
    Ok(())
}

#[test]
fn dirty_and_diverged_worktrees_park_without_opening_herdr_and_unblock_lower_priority_ticket()
-> TestResult {
    assert_unalignable_worktree_case(true)?;
    assert_unalignable_worktree_case(false)
}

#[test]
fn remote_head_moved_during_fetch_defers_without_mutating_checkout_or_opening_herdr() -> TestResult
{
    let mut h = Harness::new(false)?;
    write_ci_review_and_start_config(&mut h, 1)?;
    let fixture = setup_behind_worktree(&h)?;

    let head_b = commit_file(&fixture.pusher, "b.txt", "commit B\n", "commit B")?;
    let _head_c = commit_file(&fixture.pusher, "c.txt", "commit C\n", "commit C")?;
    run_git(&fixture.pusher, &["push", "origin", "eng-42-workflow"])?;

    let dispatcher = WorkflowDispatcher {
        config: dispatch_config_with_checkout(&h, fixture.local)?,
        commands: RealGitHerdr::new(h.root.join("worktrees"), "eng-42-workflow", &head_b),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };

    let baseline = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([ci_pr_json(&head_b, "in_progress", None)]),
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

    let failing = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([ci_pr_json(&head_b, "completed", Some("failure"))]),
    )?);
    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&failing],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    assert!(report.sent_decisions.is_empty());
    assert_eq!(report.pending_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "open"]),
        0
    );
    assert!(dispatcher.commands.state.borrow().workspaces.is_empty());
    assert_eq!(
        run_git(&fixture.worktree, &["rev-parse", "HEAD"])?,
        fixture.head_a
    );
    assert!(
        dispatcher
            .commands
            .call_index("git", |args| args.iter().any(|arg| arg == "merge"))
            .is_none()
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(state.planning().ci_attempts.is_empty());
    let ci_decision = state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "ci_failure")
        .ok_or("ci decision")?;
    assert_eq!(ci_decision.status(), DecisionStatus::Pending);
    Ok(())
}
