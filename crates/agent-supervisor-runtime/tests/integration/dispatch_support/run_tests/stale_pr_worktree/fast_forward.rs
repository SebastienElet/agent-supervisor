use serde_json::json;

use super::*;

fn assert_clean_behind_case(is_review: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, 1, true, true)?;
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
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, fixture.local)?, commands);
    let (baseline_prs, active_prs) = if is_review {
        (
            json!([]),
            json!([review_pr_json(&head_b, "PR awaiting review")]),
        )
    } else {
        (
            json!([ci_pr_json(&head_b, "in_progress", None)]),
            json!([ci_pr_json(&head_b, "completed", Some("failure"))]),
        )
    };
    let (report, _) =
        run_baseline_and_active(&h, &dispatcher, baseline_prs, json!([]), active_prs)?;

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

fn assert_existing_session_clean_behind_case(is_review: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, 1, true, true)?;
    let fixture = setup_behind_worktree(&h)?;
    assert_eq!(
        run_git(&fixture.worktree, &["rev-parse", "HEAD"])?,
        fixture.head_a
    );

    let head_b = commit_file(&fixture.pusher, "b.txt", "commit B\n", "commit B")?;
    run_git(&fixture.pusher, &["push", "origin", "eng-42-workflow"])?;

    let commands = RealGitHerdr::new(h.root.join("worktrees"), "eng-42-workflow", &head_b);
    {
        let mut st = commands.state.borrow_mut();
        st.workspaces.push(RealGitHerdr::workspace_entry(
            "w1",
            fixture.worktree.clone(),
            Some("codex"),
            "done",
        ));
        if is_review {
            "teammate".clone_into(&mut st.pr_author);
        }
    }
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, fixture.local)?, commands);
    let (baseline_prs, active_prs) = if is_review {
        (
            json!([]),
            json!([review_pr_json(&head_b, "PR awaiting review")]),
        )
    } else {
        (
            json!([ci_pr_json(&head_b, "in_progress", None)]),
            json!([ci_pr_json(&head_b, "completed", Some("failure"))]),
        )
    };
    let (report, _) =
        run_baseline_and_active(&h, &dispatcher, baseline_prs, json!([]), active_prs)?;

    assert_eq!(report.sent_decisions.len(), 1, "is_review={is_review}");
    assert_eq!(run_git(&fixture.worktree, &["rev-parse", "HEAD"])?, head_b);
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "open"]),
        0
    );
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["agent", "prompt"]),
        1
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman),
        "existing clean behind session must not park in awaiting_human (is_review={is_review})"
    );
    Ok(())
}

#[test]
fn existing_session_with_clean_behind_checkout_fast_forwards_and_dispatches() -> TestResult {
    assert_existing_session_clean_behind_case(false)?;
    assert_existing_session_clean_behind_case(true)
}
