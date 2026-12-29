use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_store::store::DecisionStatus;
use serde_json::{Value, json};

use super::{
    dispatch_support::{
        REPO,
        builders::review_pr_json,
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

fn review_dispatcher(
    h: &Harness,
    local_repo: std::path::PathBuf,
    head_sha: &str,
) -> Result<WorkflowDispatcher<RealGitHerdr>, Box<dyn std::error::Error>> {
    let commands = RealGitHerdr::new(h.root.join("worktrees"), "demo-1-workflow", head_sha);
    "teammate".clone_into(&mut commands.state.borrow_mut().pr_author);
    Ok(dispatcher_with(
        dispatch_config_with_checkout(h, local_repo)?,
        commands,
    ))
}

fn run_pr_base_passes(
    h: &Harness,
    dispatcher: &WorkflowDispatcher<RealGitHerdr>,
    issues: Value,
    head_sha: &str,
) -> Result<(agent_supervisor_runtime::run::RunReport, Source), Box<dyn std::error::Error>> {
    let baseline = Source(github_adapter_with_issues_and_prs(h, json!([]), json!([]))?);
    run_pass_at(
        h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline],
        dispatcher,
    )?;
    let active = Source(github_adapter_with_issues_and_prs(
        h,
        issues,
        json!([review_pr_json(head_sha, "DEMO-1 PR")]),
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

fn assert_pr_base_case(already_local: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, 2, true, false)?;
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

    let dispatcher = review_dispatcher(&h, repo.local, &base_sha)?;
    let (report, _) = run_pr_base_passes(&h, &dispatcher, json!([]), &base_sha)?;
    assert_eq!(
        report.sent_decisions.len(),
        1,
        "already_local={already_local}"
    );
    let created_wt = h.root.join("worktrees/demo-1-workflow");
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
    write_worktree_workflow_config(&mut h, 2, true, false)?;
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

    let dispatcher = review_dispatcher(&h, repo.local, &missing_sha)?;
    let (pass1, active) =
        run_pr_base_passes(&h, &dispatcher, json!([issue_json(&h, 2)?]), &missing_sha)?;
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

    let pass2 = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&active],
        &dispatcher,
    )?;
    assert!(pass2.sent_decisions.is_empty());
    assert_eq!(count_git_fetches(&dispatcher.commands), fetches_after_pass1);
    Ok(())
}
