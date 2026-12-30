use agent_supervisor_domain::NonEmptyText;
use serde_json::json;

use super::*;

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
    write_worktree_workflow_config(&mut h, 1, true, true)?;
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

    let dispatcher = dispatcher_with(
        dispatch_config_with_checkout(&h, fixture.local)?,
        RealGitHerdr::new(h.root.join("worktrees"), "eng-42-workflow", &head_b),
    );
    let (pass1, active) = run_baseline_and_active(
        &h,
        &dispatcher,
        json!([ci_pr_json(&head_b, "in_progress", None)]),
        json!([issue_json(&h, 12)?]),
        json!([ci_pr_json(&head_b, "completed", Some("failure"))]),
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

    let pass2 = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&active],
        &dispatcher,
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
    write_worktree_workflow_config(&mut h, 1, true, true)?;
    let fixture = setup_behind_worktree(&h)?;

    let head_b = commit_file(&fixture.pusher, "b.txt", "commit B\n", "commit B")?;
    let _head_c = commit_file(&fixture.pusher, "c.txt", "commit C\n", "commit C")?;
    run_git(&fixture.pusher, &["push", "origin", "eng-42-workflow"])?;

    let dispatcher = dispatcher_with(
        dispatch_config_with_checkout(&h, fixture.local)?,
        RealGitHerdr::new(h.root.join("worktrees"), "eng-42-workflow", &head_b),
    );
    let (report, _) = run_baseline_and_active(
        &h,
        &dispatcher,
        json!([ci_pr_json(&head_b, "in_progress", None)]),
        json!([]),
        json!([ci_pr_json(&head_b, "completed", Some("failure"))]),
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

fn assert_existing_session_unalignable_review(dirty: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, 1, true, true)?;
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

    let commands = RealGitHerdr::new(h.root.join("worktrees"), "eng-42-workflow", &head_b);
    {
        let mut st = commands.state.borrow_mut();
        st.workspaces.push(RealGitHerdr::workspace_entry(
            "w1",
            fixture.worktree.clone(),
            Some("codex"),
            "done",
        ));
        "teammate".clone_into(&mut st.pr_author);
    }
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, fixture.local)?, commands);
    let (report, _) = run_baseline_and_active(
        &h,
        &dispatcher,
        json!([]),
        json!([]),
        json!([review_pr_json(&head_b, "PR awaiting review")]),
    )?;

    assert!(report.sent_decisions.is_empty(), "dirty={dirty}");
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
    let state = h.store.load_state()?.ok_or("state")?;
    let decision = state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "review_requested")
        .ok_or("parked review_requested")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    let reason = decision
        .transitions()
        .last()
        .and_then(|t| t.reason())
        .map(NonEmptyText::as_str)
        .ok_or("park reason")?;
    assert!(reason.contains("unaligned PR checkout"), "{reason}");
    Ok(())
}

#[test]
fn existing_session_with_dirty_or_diverged_checkout_refuses_and_preserves_changes() -> TestResult {
    assert_existing_session_unalignable_review(true)?;
    assert_existing_session_unalignable_review(false)
}
