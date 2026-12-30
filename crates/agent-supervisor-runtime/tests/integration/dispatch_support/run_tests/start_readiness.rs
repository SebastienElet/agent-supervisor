use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::inspection::read_snapshot_at;
use agent_supervisor_store::store::DecisionRecord;
use serde_json::json;

use super::{
    dispatch_support::{
        REPO,
        harness::{dispatcher_with, run_pass_at},
        minute_ts,
    },
    worktree_prep_support::{
        RealGitHerdr, dispatch_config_with_checkout, github_adapter_with_issues_and_prs,
        init_bare_remote_and_clone, issue_json, run_git, write_worktree_workflow_config,
    },
    *,
};

const PROMPT_STALLED_ERR: &str = r#"herdr rejected operation: {"error":{"code":"agent_prompt_stalled","message":"agent prompt produced no observed working or blocked state within 5000 ms; current status is idle"},"id":"cli:agent:prompt"}"#;
const AGENT_NOT_READY_ERR: &str = r#"herdr rejected operation: {"error":{"code":"agent_not_ready","message":"agent work-bot is blocked during startup and is not ready for prompts"},"id":"cli:agent:start"}"#;
const START_TIMEOUT_ERR: &str = r#"herdr rejected operation: {"error":{"code":"timeout","message":"timed out waiting for interactive readiness"},"id":"cli:agent:start"}"#;
const AGENT_BLOCKED_ERR: &str = r#"herdr rejected operation: {"error":{"code":"agent_blocked","message":"agent pane-1 is blocked and requires interactive input"},"id":"cli:agent:prompt"}"#;

fn two_ticket_source(h: &Harness) -> Result<Source, Box<dyn std::error::Error>> {
    let mut issue_41 = issue_json(h, 41)?;
    *issue_41
        .pointer_mut("/scheduling/priority")
        .ok_or("priority")? = json!("P0");
    Ok(Source(github_adapter_with_issues_and_prs(
        h,
        json!([issue_41, issue_json(h, 42)?]),
        json!([]),
    )?))
}

fn empty_source(h: &Harness) -> Result<Source, Box<dyn std::error::Error>> {
    Ok(Source(github_adapter_with_issues_and_prs(
        h,
        json!([]),
        json!([]),
    )?))
}

fn setup_two_ticket_fixture(
    active_per_repo: usize,
    configure_herdr: impl FnOnce(&RealGitHerdr),
) -> Result<(Harness, WorkflowDispatcher<RealGitHerdr>, Source), Box<dyn std::error::Error>> {
    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, active_per_repo, false, false)?;
    let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;
    let head = run_git(&repo.local, &["rev-parse", "HEAD"])?;
    let commands = RealGitHerdr::new(h.root.join("worktrees"), "issue-41-workflow", &head);
    configure_herdr(&commands);
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, repo.local)?, commands);
    let baseline = empty_source(&h)?;
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline],
        &dispatcher,
    )?;
    let two_tickets = two_ticket_source(&h)?;
    Ok((h, dispatcher, two_tickets))
}

fn assert_status_healthy_with_parked_reason(
    h: &Harness,
    at: &str,
    expected_fragment: &str,
) -> TestResult {
    let snapshot = read_snapshot_at(&h.store, Some(at))?;
    assert!(
        !snapshot
            .planned
            .items
            .iter()
            .any(|item| item.reason == Reason::Degraded),
        "start readiness failure must not turn supervisor DEGRADED: {:?}",
        snapshot.planned.items
    );
    assert_eq!(
        snapshot.status.pointer("/last_attempt/outcome"),
        Some(&json!("evaluated")),
        "unexpected last_attempt: {:?}",
        snapshot.status.pointer("/last_attempt")
    );
    assert_eq!(
        snapshot.status.pointer("/last_attempt/failed_wakeup"),
        Some(&json!(false))
    );
    let parked = snapshot
        .decisions
        .iter()
        .find(|row| row.status == "awaiting_human")
        .ok_or("expected parked awaiting_human row in inspection snapshot")?;
    assert!(
        parked
            .reason
            .starts_with("agent start did not reach a ready prompt: "),
        "unexpected parked reason: {}",
        parked.reason
    );
    assert!(
        parked.reason.contains(expected_fragment),
        "expected {expected_fragment:?} in parked reason: {}",
        parked.reason
    );
    Ok(())
}

#[test]
fn stalled_prompt_parks_ticket_cleans_new_worktree_avoids_degraded_and_dispatches_unrelated_start_in_same_pass()
-> TestResult {
    let (h, dispatcher, two_tickets) = setup_two_ticket_fixture(2, |commands| {
        commands.state.borrow_mut().prompt_error_for_branch = Some((
            "issue-41-workflow".to_owned(),
            PROMPT_STALLED_ERR.to_owned(),
        ));
    })?;
    let report = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&two_tickets],
        &dispatcher,
    )?;
    assert_eq!(report.sent_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "remove"]),
        1
    );
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg == "--force"))
    );
    assert_eq!(dispatcher.commands.state.borrow().workspaces.len(), 1);

    let persisted = h.store.load_state()?.ok_or("state")?;
    assert!(
        !persisted
            .planning()
            .executions
            .contains_key(&format!("{REPO}#41")),
        "stalled start must not leak an active/unverified execution"
    );
    assert!(
        persisted
            .planning()
            .executions
            .get(&format!("{REPO}#42"))
            .is_some_and(|exec| exec.verified)
    );
    assert!(
        !persisted
            .decisions()
            .iter()
            .any(DecisionRecord::has_unverified_direct_submission),
        "rolled-back stalled start must not leave an unverified direct submission"
    );
    assert_status_healthy_with_parked_reason(&h, "2026-12-15T14:03:00Z", "agent_prompt_stalled")
}

#[test]
fn start_not_ready_and_timeout_under_single_repo_cap_do_not_hold_subsequent_unrelated_starts()
-> TestResult {
    for (err, expected_code) in [
        (AGENT_NOT_READY_ERR, "agent_not_ready"),
        (START_TIMEOUT_ERR, "timeout"),
    ] {
        let (h, dispatcher, two_tickets) = setup_two_ticket_fixture(1, |commands| {
            commands.state.borrow_mut().start_error_for_branch =
                Some(("issue-41-workflow".to_owned(), err.to_owned()));
        })?;
        let pass1 = run_pass_at(
            &h,
            minute_ts(14, 2)?,
            &dispatcher.commands,
            &[&two_tickets],
            &dispatcher,
        )?;
        assert!(pass1.sent_decisions.is_empty());
        assert_eq!(
            dispatcher
                .commands
                .count_calls("herdr", &["worktree", "remove"]),
            1
        );
        assert_status_healthy_with_parked_reason(&h, "2026-12-15T14:03:00Z", expected_code)?;

        let pass2 = run_pass_at(
            &h,
            minute_ts(14, 4)?,
            &dispatcher.commands,
            &[&two_tickets],
            &dispatcher,
        )?;
        assert_eq!(pass2.sent_decisions.len(), 1);
        let persisted = h.store.load_state()?.ok_or("state after pass2")?;
        assert!(
            persisted
                .planning()
                .executions
                .get(&format!("{REPO}#42"))
                .is_some_and(|exec| exec.verified)
        );
    }
    Ok(())
}

#[test]
fn preexisting_workspace_is_preserved_when_prompt_is_blocked() -> TestResult {
    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, 2, false, false)?;
    let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;
    let head = run_git(&repo.local, &["rev-parse", "HEAD"])?;
    let existing_wt = h.root.join("worktrees/issue-41-workflow");
    fs::create_dir_all(existing_wt.parent().ok_or("parent")?)?;
    run_git(
        &repo.local,
        &[
            "worktree",
            "add",
            "-b",
            "issue-41-workflow",
            &existing_wt.to_string_lossy(),
        ],
    )?;

    let commands = RealGitHerdr::new(h.root.join("worktrees"), "issue-41-workflow", &head);
    {
        let mut st = commands.state.borrow_mut();
        st.workspaces.push(RealGitHerdr::workspace_entry(
            "w-existing",
            existing_wt,
            Some("codex"),
            "idle",
        ));
        st.prompt_error_for_branch =
            Some(("issue-41-workflow".to_owned(), AGENT_BLOCKED_ERR.to_owned()));
    }
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, repo.local)?, commands);
    let baseline = empty_source(&h)?;
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline],
        &dispatcher,
    )?;

    let two_tickets = two_ticket_source(&h)?;
    let report = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&two_tickets],
        &dispatcher,
    )?;
    assert_eq!(report.sent_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "remove"]),
        0
    );
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["workspace", "close"]),
        0
    );
    assert!(
        dispatcher
            .commands
            .state
            .borrow()
            .workspaces
            .iter()
            .any(|ws| ws.workspace_id == "w-existing")
    );
    assert_status_healthy_with_parked_reason(&h, "2026-12-15T14:03:00Z", "agent_blocked")
}

#[test]
fn cleanup_failure_during_stalled_start_is_reported_and_transport_error_still_fails() -> TestResult
{
    let (h, dispatcher, two_tickets) = setup_two_ticket_fixture(2, |commands| {
        let mut st = commands.state.borrow_mut();
        st.prompt_error_for_branch = Some((
            "issue-41-workflow".to_owned(),
            PROMPT_STALLED_ERR.to_owned(),
        ));
        st.remove_error_for_branch =
            Some(("issue-41-workflow".to_owned(), "dirty worktree".to_owned()));
    })?;
    let report = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&two_tickets],
        &dispatcher,
    )?;
    assert_eq!(report.sent_decisions.len(), 1);
    let persisted = h.store.load_state()?.ok_or("state")?;
    let parked = persisted
        .decisions()
        .iter()
        .find(|d| d.status() == DecisionStatus::AwaitingHuman)
        .ok_or("parked #41")?;
    let reason = parked
        .transitions()
        .last()
        .and_then(|t| t.reason())
        .map(NonEmptyText::as_str)
        .ok_or("reason")?;
    assert!(
        reason.contains("agent_prompt_stalled") && reason.contains("dirty worktree"),
        "expected both stall and cleanup detail in reason: {reason}"
    );

    let (h, dispatcher, two_tickets) = setup_two_ticket_fixture(2, |commands| {
        commands.state.borrow_mut().start_error_for_branch = Some((
            "issue-41-workflow".to_owned(),
            "herdr rejected operation: simulated daemon transport error".to_owned(),
        ));
    })?;
    let report = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&two_tickets],
        &dispatcher,
    )?;
    assert_eq!(report.sent_decisions.len(), 1);
    assert!(
        report.partial_errors.iter().any(|err| err
            .message()
            .as_str()
            .contains("simulated daemon transport error")),
        "{:?}",
        report.partial_errors
    );
    let persisted = h.store.load_state()?.ok_or("state")?;
    assert!(
        persisted
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman),
        "transport error must back off rather than park for human"
    );
    assert!(
        persisted
            .planning()
            .executions
            .get(&format!("{REPO}#42"))
            .is_some_and(|exec| exec.verified)
    );
    assert!(!persisted.planning().retry_after.is_empty());
    Ok(())
}

#[test]
fn opened_worktree_closes_without_removal_on_prompt_stall() -> TestResult {
    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, 2, false, false)?;
    let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;
    let head = run_git(&repo.local, &["rev-parse", "HEAD"])?;
    let existing_wt = h.root.join("worktrees/issue-41-workflow");
    fs::create_dir_all(existing_wt.parent().ok_or("parent")?)?;
    run_git(
        &repo.local,
        &[
            "worktree",
            "add",
            "-b",
            "issue-41-workflow",
            &existing_wt.to_string_lossy(),
        ],
    )?;

    let commands = RealGitHerdr::new(h.root.join("worktrees"), "issue-41-workflow", &head);
    commands.state.borrow_mut().prompt_error_for_branch = Some((
        "issue-41-workflow".to_owned(),
        PROMPT_STALLED_ERR.to_owned(),
    ));
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, repo.local)?, commands);
    let baseline = empty_source(&h)?;
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline],
        &dispatcher,
    )?;

    let two_tickets = two_ticket_source(&h)?;
    let report = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&two_tickets],
        &dispatcher,
    )?;
    assert_eq!(report.sent_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["workspace", "close"]),
        1
    );
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "remove"]),
        0
    );
    assert!(existing_wt.is_dir());
    Ok(())
}

#[test]
fn parked_review_on_prompt_stall_does_not_auto_resume() -> TestResult {
    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, 1, true, false)?;
    let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;
    run_git(&repo.pusher, &["checkout", "-b", "review-7"])?;
    let head = run_git(&repo.pusher, &["rev-parse", "HEAD"])?;
    run_git(&repo.pusher, &["push", "-u", "origin", "review-7"])?;
    run_git(&repo.local, &["fetch", "origin", "review-7"])?;
    let commands = RealGitHerdr::new(h.root.join("worktrees"), "review-7", &head);
    commands.state.borrow_mut().pr_author = "contributor".to_owned();
    commands.state.borrow_mut().prompt_error_for_branch =
        Some(("review-7".to_owned(), PROMPT_STALLED_ERR.to_owned()));
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, repo.local)?, commands);
    let pr = json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": "Review PR",
        "state": "open",
        "is_draft": false,
        "head_sha": head,
        "author": "contributor",
        "destination_branch": "main",
        "updated_at": "2026-12-15T14:01:00Z",
        "ci_runs": [],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": [],
        "requested_reviewers": ["work-bot"]
    });
    let review_source = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([pr]),
    )?);
    let baseline = empty_source(&h)?;
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline],
        &dispatcher,
    )?;
    let pass1 = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&review_source],
        &dispatcher,
    )?;
    assert!(pass1.sent_decisions.is_empty());
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["agent", "prompt"]),
        1
    );

    let pass2 = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&review_source],
        &dispatcher,
    )?;
    assert!(pass2.sent_decisions.is_empty());
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["agent", "prompt"]),
        1,
        "parked review must not auto-resume into a stall loop"
    );
    assert_status_healthy_with_parked_reason(&h, "2026-12-15T14:05:00Z", "agent_prompt_stalled")
}
