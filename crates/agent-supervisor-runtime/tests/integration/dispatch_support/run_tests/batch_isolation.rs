use std::{
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_runtime::{
    control,
    run::{RunStatus, execute_run_pass_with_self_update_runner},
    self_update::SelfUpdateStatus,
};
use serde_json::json;

use super::{
    dispatch_support::{
        REPO,
        harness::{dispatcher_with, run_pass_at},
        minute_ts,
    },
    worktree_prep_support::{
        RealGitHerdr, SimUpdater, dispatch_config_with_checkout,
        github_adapter_with_issues_and_prs, init_bare_remote_and_clone, issue_json, pass_options,
        run_git, setup_self_update_fixture, write_worktree_workflow_config,
    },
    *,
};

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

fn assert_first_skipped_without_parking_and_second_verified(h: &Harness) -> TestResult {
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
    assert!(
        persisted
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman)
    );
    Ok(())
}

fn assert_two_ticket_same_pass_case(reopen_in_herdr: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, 2, false, false)?;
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
    let updater = SimUpdater::new(h.store.clone());
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, local_repo)?, commands);
    let wakeup = WakeupPolicy::default();

    let baseline = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([]),
    )?);
    execute_run_pass_with_self_update_runner(
        &h.store,
        minute_ts(14, 0)?,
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
        minute_ts(14, 2)?,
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
    assert!(
        report
            .partial_errors
            .iter()
            .any(|err| err.message().as_str().contains("fix/demo-41-follow-up")),
        "{:?}",
        report.partial_errors
    );
    assert_first_skipped_without_parking_and_second_verified(&h)?;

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
    let updater = SimUpdater::new(h.store.clone());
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
    write_worktree_workflow_config(&mut h, 1, false, false)?;
    let (local_repo, conflicting_wt, head) = setup_conflicting_ticket_worktree(&h)?;

    let commands = RealGitHerdr::new(h.root.join("worktrees"), "issue-41-workflow", &head);
    commands.state.borrow_mut().create_collision_for_branch = Some((
        "issue-41-workflow".to_owned(),
        format!(
            "worktree_create_failed: fatal: '{}' already exists",
            conflicting_wt.display()
        ),
    ));
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, local_repo)?, commands);
    let baseline = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([]),
    )?);
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline],
        &dispatcher,
    )?;

    let two_tickets = two_ticket_source(&h)?;
    let pass1 = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&two_tickets],
        &dispatcher,
    )?;
    assert!(pass1.sent_decisions.is_empty());

    assert_paused_and_locked_skip_updater(&h, &dispatcher, &two_tickets)?;

    let pass2 = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&two_tickets],
        &dispatcher,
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

#[cfg(unix)]
struct SlowCreateHerdrCommands {
    inner: RealGitHerdr,
    fake_herdr: PathBuf,
    short_timeout: std::time::Duration,
}

#[cfg(unix)]
impl agent_supervisor_runtime::run::HerdrSource for SlowCreateHerdrCommands {
    fn read_snapshot(
        &self,
    ) -> Result<
        agent_supervisor_process::herdr::HerdrSnapshot,
        agent_supervisor_process::herdr::HerdrError,
    > {
        self.inner.read_snapshot()
    }
}

#[cfg(unix)]
impl agent_supervisor_runtime::run::dispatch::DispatchCommand for SlowCreateHerdrCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<serde_json::Value, RunError> {
        if program == "herdr"
            && args.first().map(String::as_str) == Some("worktree")
            && args.get(1).map(String::as_str) == Some("create")
        {
            use agent_supervisor_process::command::{JsonCommandRunner, SystemJsonCommandRunner};

            let runner = SystemJsonCommandRunner {
                timeout: self.short_timeout,
            };
            let result = runner
                .run(&self.fake_herdr.to_string_lossy(), args)
                .map_err(|message| RunError::WakeupDispatch { message })?;
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            let branch =
                crate::dispatch::dispatch_support::builders::flag_value(&words, "--branch")
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: "missing --branch".to_owned(),
                    })?;
            let wt_path = self.inner.state.borrow().worktrees_dir.join(branch);
            let mut st = self.inner.state.borrow_mut();
            let id = st.next_id;
            st.next_id += 1;
            st.workspaces.push(RealGitHerdr::workspace_entry(
                &format!("w{id}"),
                wt_path,
                None,
                "idle",
            ));
            return Ok(result);
        }
        self.inner.run(program, args)
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.inner.run_text(program, args)
    }
}

#[cfg(unix)]
#[test]
fn slow_herdr_worktree_create_longer_than_short_timeout_starts_agent_in_same_pass() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let mut h = Harness::new(false)?;
    write_worktree_workflow_config(&mut h, 2, false, false)?;
    let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;
    let head = run_git(&repo.local, &["rev-parse", "HEAD"])?;
    let worktrees_dir = h.root.join("worktrees");
    fs::create_dir_all(&worktrees_dir)?;

    let fake_herdr = h.root.join("herdr");
    let script = format!(
        r#"#!/bin/sh
set -eu
cwd=""
branch=""
while [ $# -gt 0 ]; do
  case "$1" in
    --cwd) cwd="$2"; shift 2 ;;
    --branch) branch="$2"; shift 2 ;;
    *) shift ;;
  esac
done
sleep 0.25
wt="{}/{}"
git -C "$cwd" worktree add -b "$branch" "$wt" >/dev/null 2>&1
printf '{{"result":{{"type":"worktree_created","workspace":{{"workspace_id":"w1"}},"root_pane":{{"pane_id":"pane-w1"}},"already_open":false}}}}\n'
"#,
        worktrees_dir.display(),
        "$branch"
    );
    fs::write(&fake_herdr, script)?;
    fs::set_permissions(&fake_herdr, fs::Permissions::from_mode(0o755))?;

    let commands = SlowCreateHerdrCommands {
        inner: RealGitHerdr::new(worktrees_dir, "issue-41-workflow", &head),
        fake_herdr,
        short_timeout: std::time::Duration::from_millis(100),
    };
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, repo.local)?, commands);
    let baseline = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([]),
    )?);
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline],
        &dispatcher,
    )?;

    let single = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_json(&h, 41)?]),
        json!([]),
    )?);
    let report = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&single],
        &dispatcher,
    )?;
    assert_eq!(report.status, RunStatus::Evaluated);
    assert_eq!(report.sent_decisions.len(), 1);
    let persisted = h.store.load_state()?.ok_or("state")?;
    assert!(
        persisted
            .planning()
            .executions
            .get(&format!("{REPO}#41"))
            .is_some_and(|exec| exec.verified)
    );
    Ok(())
}

#[test]
fn any_dispatch_error_on_first_candidate_skips_with_backoff_and_starts_second_candidate()
-> TestResult {
    use agent_supervisor_planning::Reason;
    use agent_supervisor_runtime::{inspection::read_snapshot_at, observations::Observations};

    for (label, configure) in [
        (
            "worktree_create_timeout",
            Box::new(|commands: &RealGitHerdr| {
                commands.state.borrow_mut().create_collision_for_branch = Some((
                    "issue-41-workflow".to_owned(),
                    "herdr execution failed: TimedOut { timeout_ms: 20000 }".to_owned(),
                ));
            }) as Box<dyn Fn(&RealGitHerdr)>,
        ),
        (
            "agent_start_transport_error",
            Box::new(|commands: &RealGitHerdr| {
                commands.state.borrow_mut().start_error_for_branch = Some((
                    "issue-41-workflow".to_owned(),
                    "herdr rejected operation: simulated daemon transport error".to_owned(),
                ));
            }) as Box<dyn Fn(&RealGitHerdr)>,
        ),
    ] {
        let mut h = Harness::new(false)?;
        write_worktree_workflow_config(&mut h, 2, false, false)?;
        let repo = init_bare_remote_and_clone(&h.root, &format!("git@github.com:{REPO}.git"))?;
        let head = run_git(&repo.local, &["rev-parse", "HEAD"])?;
        let commands = RealGitHerdr::new(h.root.join("worktrees"), "issue-41-workflow", &head);
        configure(&commands);
        let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, repo.local)?, commands);
        let baseline = Source(github_adapter_with_issues_and_prs(
            &h,
            json!([]),
            json!([]),
        )?);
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
        assert_eq!(report.status, RunStatus::Evaluated, "{label}");
        assert_eq!(report.sent_decisions.len(), 1, "{label}");
        assert!(!report.partial_errors.is_empty(), "{label}");

        let persisted = h.store.load_state()?.ok_or("state")?;
        assert!(
            !persisted
                .planning()
                .executions
                .contains_key(&format!("{REPO}#41")),
            "{label}"
        );
        assert!(
            persisted
                .planning()
                .executions
                .get(&format!("{REPO}#42"))
                .is_some_and(|exec| exec.verified),
            "{label}"
        );
        assert!(!persisted.planning().retry_after.is_empty(), "{label}");

        let observations = Observations::load(h.store.paths())?;
        let last_pass = observations.passes.last().ok_or("last pass")?;
        assert_eq!(last_pass.outcome, "evaluated", "{label}");
        assert!(!last_pass.failed_wakeup, "{label}");

        let snapshot = read_snapshot_at(&h.store, Some("2026-12-15T14:03:00Z"))?;
        assert!(
            !snapshot
                .planned
                .items
                .iter()
                .any(|item| item.reason == Reason::Degraded),
            "{label}: unexpected Degraded: {:?}",
            snapshot.planned.items
        );
    }
    Ok(())
}
