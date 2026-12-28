use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_runtime::{
    control,
    run::{
        DisabledWakeupDispatcher, RunPolicies, RunStatus, dispatch::WorkflowDispatcher,
        execute_run_pass_with_self_update_runner, run_pass_with_planning,
    },
    self_update::SelfUpdateStatus,
};
use agent_supervisor_store::store::DecisionStatus;
use serde_json::json;

use super::{
    worktree_prep_support::{
        RealGitHerdr, SimUpdater, dispatch_config_with_checkout,
        github_adapter_with_issues_and_prs, init_bare_remote_and_clone, issue_json, pass_options,
        run_git, setup_self_update_fixture,
    },
    *,
};
use crate::dispatch::dispatch_support::{Harness, REPO, TestResult};

fn write_two_ticket_config(h: &mut Harness, new_starts_per_pass: usize) -> TestResult {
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

fn setup_conflicting_ticket_worktree(
    h: &Harness,
) -> Result<(PathBuf, PathBuf, String), Box<dyn std::error::Error>> {
    let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;
    let conflicting_wt = h.root.join("worktrees/issue-41-workflow");
    fs::create_dir_all(conflicting_wt.parent().ok_or("parent")?)?;
    run_git(
        &repo.local,
        &[
            "worktree",
            "add",
            "-b",
            "fix/demo-41-follow-up",
            &conflicting_wt.to_string_lossy(),
        ],
    )?;
    fs::write(conflicting_wt.join("keep.txt"), "existing checkout\n")?;
    let head = run_git(&conflicting_wt, &["rev-parse", "HEAD"])?;
    Ok((repo.local, conflicting_wt, head))
}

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

fn assert_conflicting_checkout_preserved(wt: &Path, expected_head: &str) -> TestResult {
    assert_eq!(
        run_git(wt, &["branch", "--show-current"])?,
        "fix/demo-41-follow-up"
    );
    assert_eq!(run_git(wt, &["rev-parse", "HEAD"])?, expected_head);
    assert_eq!(
        fs::read_to_string(wt.join("keep.txt"))?,
        "existing checkout\n"
    );
    Ok(())
}

fn assert_first_parked_and_second_verified(h: &Harness) -> TestResult {
    let persisted = h.store.load_state()?.ok_or("state")?;
    assert!(
        !persisted
            .planning()
            .executions
            .contains_key(&format!("{REPO}#41"))
    );
    assert!(
        persisted
            .planning()
            .executions
            .get(&format!("{REPO}#42"))
            .is_some_and(|exec| exec.verified)
    );
    let parked = persisted
        .decisions()
        .iter()
        .find(|d| d.status() == DecisionStatus::AwaitingHuman)
        .ok_or("parked #41 decision")?;
    let reason = parked
        .transitions()
        .last()
        .and_then(|t| t.reason())
        .map(NonEmptyText::as_str)
        .ok_or("reason")?;
    assert!(reason.contains("fix/demo-41-follow-up"), "{reason}");
    Ok(())
}

fn assert_two_ticket_same_pass_case(reopen_in_herdr: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    write_two_ticket_config(&mut h, 2)?;
    let (local_repo, conflicting_wt, head_before) = setup_conflicting_ticket_worktree(&h)?;

    let commands = RealGitHerdr::new(h.root.join("worktrees"), "issue-41-workflow", &head_before);
    if reopen_in_herdr {
        commands.state.borrow_mut().force_worktree_list_error_count = 1;
        commands.state.borrow_mut().forced_open_path_for_branch =
            Some(("issue-41-workflow".to_owned(), conflicting_wt.clone()));
    } else {
        commands.state.borrow_mut().create_collision_for_branch = Some((
            "issue-41-workflow".to_owned(),
            format!(
                "worktree_create_failed: fatal: '{}' already exists",
                conflicting_wt.display()
            ),
        ));
    }

    let (self_update_cfg, after_head) = setup_self_update_fixture(&h.root)?;
    let updater = SimUpdater {
        store: h.store.clone(),
        observed_run_lock_busy: AtomicBool::new(false),
        observed_update_lock_busy: AtomicBool::new(false),
        build_calls: AtomicUsize::new(0),
    };
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config_with_checkout(&h, local_repo)?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let wakeup = WakeupPolicy::default();

    let baseline = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([]),
    )?);
    execute_run_pass_with_self_update_runner(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &dispatcher.commands,
        &[&baseline],
        &Quota,
        &dispatcher,
        None,
        pass_options(&h.policy, &wakeup, None),
    )
    .result?;

    let two_tickets = two_ticket_source(&h)?;
    let outcome = execute_run_pass_with_self_update_runner(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&two_tickets],
        &Quota,
        &dispatcher,
        Some(&updater),
        pass_options(&h.policy, &wakeup, Some(&self_update_cfg)),
    );

    let report = outcome.result?;
    assert_eq!(report.sent_decisions.len(), 1, "reopen={reopen_in_herdr}");
    if reopen_in_herdr {
        assert_eq!(
            dispatcher
                .commands
                .count_calls("herdr", &["workspace", "close"]),
            1
        );
    }
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "remove"]),
        0
    );
    assert_eq!(dispatcher.commands.state.borrow().workspaces.len(), 1);
    assert!(
        dispatcher
            .commands
            .state
            .borrow()
            .workspaces
            .iter()
            .all(|ws| ws.checkout_path != conflicting_wt && ws.agent.is_some())
    );
    assert_conflicting_checkout_preserved(&conflicting_wt, &head_before)?;
    assert_first_parked_and_second_verified(&h)?;

    assert!(!updater.observed_run_lock_busy.load(Ordering::SeqCst));
    assert!(updater.observed_update_lock_busy.load(Ordering::SeqCst));
    assert_eq!(updater.build_calls.load(Ordering::SeqCst), 1);
    let update = outcome.self_update.as_ref().ok_or("expected self_update")?;
    assert_eq!(update.status, SelfUpdateStatus::Updated);
    assert_eq!(update.to_commit.as_deref(), Some(after_head.as_str()));
    Ok(())
}

#[test]
fn reopened_conflicting_worktree_closes_empty_workspace_parks_first_ticket_and_dispatches_second_in_same_pass()
-> TestResult {
    assert_two_ticket_same_pass_case(true)?;
    assert_two_ticket_same_pass_case(false)
}

fn assert_paused_and_locked_skip_updater(
    h: &Harness,
    dispatcher: &WorkflowDispatcher<RealGitHerdr>,
    two_tickets: &Source,
) -> TestResult {
    let (self_update_cfg, _) = setup_self_update_fixture(&h.root)?;
    let updater = SimUpdater {
        store: h.store.clone(),
        observed_run_lock_busy: AtomicBool::new(false),
        observed_update_lock_busy: AtomicBool::new(false),
        build_calls: AtomicUsize::new(0),
    };
    let wakeup = WakeupPolicy::default();

    control::set_paused(h.store.paths(), true)?;
    let paused_outcome = execute_run_pass_with_self_update_runner(
        &h.store,
        Timestamp::parse("2026-12-15T14:03:30Z")?,
        &dispatcher.commands,
        &[two_tickets],
        &Quota,
        dispatcher,
        Some(&updater),
        pass_options(&h.policy, &wakeup, Some(&self_update_cfg)),
    );
    assert_eq!(paused_outcome.result?.status, RunStatus::Paused);
    assert!(paused_outcome.self_update.is_none());
    control::set_paused(h.store.paths(), false)?;

    let held_lock = h.lock()?;
    let busy_outcome = execute_run_pass_with_self_update_runner(
        &h.store,
        Timestamp::parse("2026-12-15T14:03:50Z")?,
        &dispatcher.commands,
        &[two_tickets],
        &Quota,
        dispatcher,
        Some(&updater),
        pass_options(&h.policy, &wakeup, Some(&self_update_cfg)),
    );
    assert_eq!(busy_outcome.result?.status, RunStatus::LockedBusy);
    assert!(busy_outcome.self_update.is_none());
    assert_eq!(updater.build_calls.load(Ordering::SeqCst), 0);
    held_lock.release()?;
    Ok(())
}

#[test]
fn one_start_limit_conflict_does_not_monopolize_subsequent_pass_and_respects_pause_and_lock()
-> TestResult {
    let mut h = Harness::new(false)?;
    write_two_ticket_config(&mut h, 1)?;
    let (local_repo, conflicting_wt, head) = setup_conflicting_ticket_worktree(&h)?;

    let commands = RealGitHerdr::new(h.root.join("worktrees"), "issue-41-workflow", &head);
    commands.state.borrow_mut().create_collision_for_branch = Some((
        "issue-41-workflow".to_owned(),
        format!(
            "worktree_create_failed: fatal: '{}' already exists",
            conflicting_wt.display()
        ),
    ));
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config_with_checkout(&h, local_repo)?,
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

    let two_tickets = two_ticket_source(&h)?;
    let pass1 = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&two_tickets],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(pass1.sent_decisions.is_empty());

    assert_paused_and_locked_skip_updater(&h, &dispatcher, &two_tickets)?;

    let pass2 = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:04:00Z")?,
        &dispatcher.commands,
        &[&two_tickets],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(pass2.sent_decisions.len(), 1);
    let persisted = h.store.load_state()?.ok_or("state")?;
    assert!(
        persisted
            .planning()
            .executions
            .get(&format!("{REPO}#42"))
            .is_some_and(|exec| exec.verified)
    );
    Ok(())
}
