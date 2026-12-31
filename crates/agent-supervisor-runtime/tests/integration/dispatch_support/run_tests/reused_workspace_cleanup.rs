use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    time::Duration,
};

use agent_supervisor_domain::{
    ActorId, ErrorCode, Forge, HerdrId, PullRequestNumber, RepositoryId,
};
use agent_supervisor_forge::cleanup::{CleanupForgePort, CleanupIssue, CleanupPullRequestSummary};
use agent_supervisor_process::{
    git::SystemGitAdapter,
    herdr::{
        AgentStatus, HerdrError, HerdrSnapshot, HerdrWorkspacePort, WorkspaceSummary,
        WorkspaceWorktree,
    },
};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    run::{
        HerdrSource, RunError, RunStatus,
        dispatch::{DispatchCommand, WorkflowDispatcher},
    },
};
use agent_supervisor_store::cleanup::{SessionCleanup, WorkspaceLaunch};
use serde_json::{Value, json};

use super::{
    dispatch_support::{
        harness::{MutableAdapter, dispatcher_with, run_pass_at},
        minute_ts,
    },
    worktree_prep_support::{
        RealGitHerdr, dispatch_config_with_checkout, github_adapter_with_issues_and_prs, init_repo,
        issue_json, run_git, write_worktree_workflow_config,
    },
    *,
};

struct ReusedWorkspaceHerdr {
    inner: RealGitHerdr,
    repo_root: PathBuf,
    fail_after_create_once: Cell<bool>,
    hide_workspaces_once: Cell<bool>,
    open_returns_already_open: Cell<bool>,
    closed_workspaces: RefCell<Vec<HerdrId>>,
}

impl ReusedWorkspaceHerdr {
    fn new(repo_root: PathBuf, worktrees_dir: PathBuf, head: &str) -> Self {
        Self {
            inner: RealGitHerdr::new(worktrees_dir, "issue-1-workflow", head),
            repo_root,
            fail_after_create_once: Cell::new(false),
            hide_workspaces_once: Cell::new(false),
            open_returns_already_open: Cell::new(false),
            closed_workspaces: RefCell::new(Vec::new()),
        }
    }

    fn mark_done(&self, completion_seq: u64) {
        let mut st = self.inner.state.borrow_mut();
        for ws in &mut st.workspaces {
            "done".clone_into(&mut ws.status);
            ws.seq += 1;
            ws.completion_seq = Some(completion_seq);
        }
    }
}

impl DispatchCommand for ReusedWorkspaceHerdr {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) if self.hide_workspaces_once.replace(false) => {
                Ok(json!({
                    "result": {
                        "snapshot": {
                            "workspaces": [],
                            "panes": [],
                            "agents": []
                        }
                    }
                }))
            }
            ("herdr", ["worktree", "create", ..]) if self.fail_after_create_once.replace(false) => {
                let _ = self.inner.run(program, args)?;
                Err(RunError::WakeupDispatch {
                    message: "herdr worktree create timed out".to_owned(),
                })
            }
            ("herdr", ["worktree", "open", ..]) if self.open_returns_already_open.get() => {
                let st = self.inner.state.borrow();
                let ws = st
                    .workspaces
                    .first()
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: "expected existing open workspace".to_owned(),
                    })?;
                Ok(json!({
                    "result": {
                        "type": "worktree_opened",
                        "workspace": {"workspace_id": ws.workspace_id},
                        "root_pane": {"pane_id": ws.pane_id},
                        "already_open": true
                    }
                }))
            }
            _ => self.inner.run(program, args),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.inner.run_text(program, args)
    }
}

impl HerdrSource for ReusedWorkspaceHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.inner.read_snapshot()
    }
}

impl HerdrWorkspacePort for ReusedWorkspaceHerdr {
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String> {
        let st = self.inner.state.borrow();
        st.workspaces
            .iter()
            .map(|ws| {
                Ok(WorkspaceSummary {
                    id: HerdrId::parse(&ws.workspace_id).map_err(|err| err.to_string())?,
                    label: Some("#1".to_owned()),
                    agent_status: ws
                        .status
                        .parse::<AgentStatus>()
                        .unwrap_or(AgentStatus::Unknown),
                    worktree: Some(WorkspaceWorktree {
                        checkout_path: ws.checkout_path.clone(),
                        repo_root: Some(self.repo_root.clone()),
                        is_linked_worktree: true,
                    }),
                    tab_count: 1,
                    pane_count: 1,
                    terminal_id: Some(
                        HerdrId::parse(&ws.terminal_id).map_err(|err| err.to_string())?,
                    ),
                    pane_id: Some(HerdrId::parse(&ws.pane_id).map_err(|err| err.to_string())?),
                    agent_name: None,
                    completion_seq: ws.completion_seq,
                })
            })
            .collect()
    }

    fn close_workspace(&self, workspace_id: &HerdrId) -> Result<(), String> {
        self.closed_workspaces
            .borrow_mut()
            .push(workspace_id.clone());
        self.inner
            .state
            .borrow_mut()
            .workspaces
            .retain(|ws| ws.workspace_id != workspace_id.as_str());
        Ok(())
    }
}

struct UnusedCleanupForge;

impl CleanupForgePort for UnusedCleanupForge {
    fn authenticated_actor(&self) -> Result<ActorId, String> {
        ActorId::parse("work-bot").map_err(|err| err.to_string())
    }

    fn view_issue(
        &self,
        _repository: &RepositoryId,
        _number: PullRequestNumber,
    ) -> Result<CleanupIssue, String> {
        Err("unused".to_owned())
    }

    fn list_pull_requests_for_branch(
        &self,
        _repository: &RepositoryId,
        _branch: &str,
    ) -> Result<Vec<CleanupPullRequestSummary>, String> {
        Ok(Vec::new())
    }
}

fn closed_issue_json(h: &Harness, number: u64) -> Result<Value, Box<dyn std::error::Error>> {
    let mut issue = issue_json(h, number)?;
    *issue.get_mut("state").ok_or("state")? = json!("closed");
    Ok(issue)
}

fn finish_and_run_cleanup(
    h: &Harness,
    dispatcher: &WorkflowDispatcher<ReusedWorkspaceHerdr>,
    source: &MutableAdapter,
    done_minute: u8,
) -> TestResult {
    dispatcher.commands.mark_done(1);
    run_pass_at(
        h,
        minute_ts(14, done_minute)?,
        &dispatcher.commands,
        &[source],
        dispatcher,
    )?;
    run_pass_at(
        h,
        minute_ts(14, done_minute + 6)?,
        &dispatcher.commands,
        &[source],
        dispatcher,
    )?;
    source.set(github_adapter_with_issues_and_prs(
        h,
        json!([closed_issue_json(h, 1)?]),
        json!([]),
    )?);
    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state before cleanup")?;
    let snapshot = dispatcher.commands.read_snapshot()?;
    let adapters = vec![source.0.borrow().clone()];
    let sources: Vec<&dyn AdapterSource> = vec![source];
    let git = SystemGitAdapter {
        timeout: Duration::from_secs(10),
    };
    run_with_ports(
        &lock,
        &mut state,
        &CleanupInputs {
            policy: &h.policy,
            snapshot: &snapshot,
            adapters: &adapters,
            sources: &sources,
        },
        &CleanupPorts {
            github: &UnusedCleanupForge,
            herdr: &dispatcher.commands,
            git: &git,
        },
    )?;
    lock.release()?;
    Ok(())
}

fn setup_reused_fixture() -> Result<(Harness, PathBuf, PathBuf, String), Box<dyn std::error::Error>>
{
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    let worktrees = h.root.join("worktrees");
    init_repo(&main_repo, Some(&format!("git@github.com:{REPO}.git")))?;
    let head = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    write_worktree_workflow_config(&mut h, 2, false, false)?;
    Ok((h, main_repo, worktrees, head))
}

fn create_linked_worktree(
    main_repo: &Path,
    worktrees: &Path,
    branch: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    std::fs::create_dir_all(worktrees)?;
    let wt_path = worktrees.join(branch);
    run_git(
        main_repo,
        &["worktree", "add", "-b", branch, &wt_path.to_string_lossy()],
    )?;
    Ok(wt_path)
}

fn assert_isolated_worktree_create_timeout(
    h: &Harness,
    dispatcher: &WorkflowDispatcher<ReusedWorkspaceHerdr>,
    source: &MutableAdapter,
) -> TestResult {
    let failed = run_pass_at(
        h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[source],
        dispatcher,
    )?;
    assert_eq!(failed.status, RunStatus::Evaluated);
    assert!(failed.sent_decisions.is_empty());
    assert!(
        failed.partial_errors.iter().any(|err| {
            err.code().map(ErrorCode::as_str) == Some("dispatch_failed")
                && err
                    .message()
                    .as_str()
                    .contains("herdr worktree create timed out")
        }),
        "{:?}",
        failed.partial_errors
    );
    assert_eq!(dispatcher.commands.inner.state.borrow().workspaces.len(), 1);
    let after_fail = h.store.load_state()?.ok_or("state after failed pass")?;
    assert!(after_fail.planning().session_cleanups.is_empty());
    assert!(after_fail.planning().executions.is_empty());
    assert!(!after_fail.planning().retry_after.is_empty());

    let backed_off = run_pass_at(
        h,
        minute_ts(14, 3)?,
        &dispatcher.commands,
        &[source],
        dispatcher,
    )?;
    assert!(backed_off.sent_decisions.is_empty());
    assert_eq!(
        dispatcher
            .commands
            .inner
            .count_calls("herdr", &["agent", "start"]),
        0
    );
    Ok(())
}

#[test]
fn reused_workspace_after_failed_worktree_create_records_launch_and_closes_on_cleanup() -> TestResult
{
    let (h, main_repo, worktrees, head) = setup_reused_fixture()?;
    let herdr = ReusedWorkspaceHerdr::new(main_repo.clone(), worktrees, &head);
    herdr.fail_after_create_once.set(true);
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo)?, herdr);
    let source = MutableAdapter::new(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_json(&h, 1)?]),
        json!([]),
    )?);

    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_isolated_worktree_create_timeout(&h, &dispatcher, &source)?;

    let reused = run_pass_at(
        &h,
        minute_ts(14, 8)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(reused.sent_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .inner
            .count_calls("herdr", &["worktree", "create"]),
        1
    );
    assert_eq!(
        dispatcher
            .commands
            .inner
            .count_calls("herdr", &["agent", "start"]),
        1
    );

    let after_reuse = h.store.load_state()?.ok_or("state after reuse")?;
    let record = after_reuse
        .planning()
        .session_cleanups
        .get("term-1")
        .ok_or("cleanup record after reuse")?;
    let launch = record
        .launch
        .as_ref()
        .ok_or("expected non-null launch on reused workspace")?;
    assert!(!record.legacy_recovery_blocked);
    assert_eq!(launch.workspace.as_str(), "w1");
    assert_eq!(launch.root_pane.as_str(), "pane-1");
    assert_eq!(launch.branch, "issue-1-workflow");

    finish_and_run_cleanup(&h, &dispatcher, &source, 11)?;

    let final_state = h.store.load_state()?.ok_or("final state")?;
    let final_record = final_state
        .planning()
        .session_cleanups
        .get("term-1")
        .ok_or("final cleanup record")?;
    assert!(final_record.closed, "events: {:?}", final_record.events);
    assert!(final_record.launch.is_some());
    assert!(!final_record.legacy_recovery_blocked);
    assert_eq!(
        dispatcher.commands.closed_workspaces.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    Ok(())
}

#[test]
fn already_open_worktree_reused_to_start_agent_records_launch_and_closes_on_cleanup() -> TestResult
{
    let (h, main_repo, worktrees, head) = setup_reused_fixture()?;
    let wt_path = create_linked_worktree(&main_repo, &worktrees, "issue-1-workflow")?;
    let herdr = ReusedWorkspaceHerdr::new(main_repo.clone(), worktrees, &head);
    herdr
        .inner
        .state
        .borrow_mut()
        .workspaces
        .push(RealGitHerdr::workspace_entry("w1", wt_path, None, "idle"));
    herdr.hide_workspaces_once.set(true);
    herdr.open_returns_already_open.set(true);
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo)?, herdr);
    let source = MutableAdapter::new(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_json(&h, 1)?]),
        json!([]),
    )?);

    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    let reused = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(reused.sent_decisions.len(), 1);

    let after_reuse = h.store.load_state()?.ok_or("state after reuse")?;
    let record = after_reuse
        .planning()
        .session_cleanups
        .get("term-w1")
        .ok_or("cleanup record after already_open reuse")?;
    let launch = record
        .launch
        .as_ref()
        .ok_or("expected non-null launch on already_open reuse")?;
    assert!(!record.legacy_recovery_blocked);
    assert_eq!(launch.workspace.as_str(), "w1");
    assert_eq!(launch.root_pane.as_str(), "pane-w1");
    assert_eq!(launch.branch, "issue-1-workflow");

    finish_and_run_cleanup(&h, &dispatcher, &source, 5)?;

    let final_state = h.store.load_state()?.ok_or("final state")?;
    let final_record = final_state
        .planning()
        .session_cleanups
        .get("term-w1")
        .ok_or("final cleanup record")?;
    assert!(final_record.closed, "events: {:?}", final_record.events);
    assert!(final_record.launch.is_some());
    assert!(!final_record.legacy_recovery_blocked);
    assert_eq!(
        dispatcher.commands.closed_workspaces.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    Ok(())
}

#[test]
fn reused_workspace_belonging_to_different_work_id_is_skipped_as_ownership_unverified() -> TestResult
{
    for same_terminal in [true, false] {
        let (h, main_repo, worktrees, head) = setup_reused_fixture()?;
        let wt_path = create_linked_worktree(&main_repo, &worktrees, "issue-1-workflow")?;
        let herdr = ReusedWorkspaceHerdr::new(main_repo.clone(), worktrees, &head);
        herdr
            .inner
            .state
            .borrow_mut()
            .workspaces
            .push(RealGitHerdr::workspace_entry(
                "w1",
                wt_path.clone(),
                None,
                "idle",
            ));
        let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo)?, herdr);
        let source = MutableAdapter::new(github_adapter_with_issues_and_prs(
            &h,
            json!([issue_json(&h, 1)?]),
            json!([]),
        )?);

        run_pass_at(
            &h,
            minute_ts(14, 0)?,
            &dispatcher.commands,
            &[&source],
            &dispatcher,
        )?;

        let lock = h.lock()?;
        let mut state = lock.load_state()?.ok_or("state")?;
        let other_terminal = if same_terminal {
            "term-w1"
        } else {
            "term-other"
        };
        state.planning_mut().session_cleanups.insert(
            other_terminal.to_owned(),
            SessionCleanup::new(
                format!("{REPO}#99"),
                Some(WorkspaceLaunch {
                    workspace: HerdrId::parse("w1")?,
                    root_pane: HerdrId::parse("pane-w1")?,
                    checkout: wt_path,
                    runtime: agent_supervisor_domain::HerdrRuntime::Tui,
                    legacy_agent_name: None,
                    repository: RepositoryId::parse(REPO)?,
                    forge: Forge::Github,
                    branch: "issue-1-workflow".to_owned(),
                }),
            ),
        );
        lock.save_state(&state)?;
        lock.release()?;

        let pass = run_pass_at(
            &h,
            minute_ts(14, 2)?,
            &dispatcher.commands,
            &[&source],
            &dispatcher,
        )?;
        assert_eq!(pass.sent_decisions.len(), 1);

        finish_and_run_cleanup(&h, &dispatcher, &source, 5)?;

        let final_state = h.store.load_state()?.ok_or("final state")?;
        let final_record = final_state
            .planning()
            .session_cleanups
            .get("term-w1")
            .ok_or("final cleanup record")?;
        assert!(!final_record.closed, "same_terminal={same_terminal}");
        assert!(
            final_record
                .events
                .iter()
                .any(|event| event.outcome == "skipped:workspace_ownership_unverified"),
            "same_terminal={same_terminal}: {:?}",
            final_record.events
        );
        assert!(
            dispatcher.commands.closed_workspaces.borrow().is_empty(),
            "same_terminal={same_terminal}"
        );
    }
    Ok(())
}

#[test]
fn pre_existing_workspace_with_running_agent_and_no_prior_launch_remains_unverified() -> TestResult
{
    let (h, main_repo, worktrees, head) = setup_reused_fixture()?;
    let wt_path = create_linked_worktree(&main_repo, &worktrees, "issue-1-workflow")?;
    let herdr = ReusedWorkspaceHerdr::new(main_repo.clone(), worktrees, &head);
    herdr
        .inner
        .state
        .borrow_mut()
        .workspaces
        .push(RealGitHerdr::workspace_entry(
            "w1",
            wt_path,
            Some("codex"),
            "idle",
        ));
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo)?, herdr);
    let source = MutableAdapter::new(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_json(&h, 1)?]),
        json!([]),
    )?);

    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    let pass = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(pass.sent_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .inner
            .count_calls("herdr", &["agent", "start"]),
        0
    );

    finish_and_run_cleanup(&h, &dispatcher, &source, 5)?;

    let final_state = h.store.load_state()?.ok_or("final state")?;
    let final_record = final_state
        .planning()
        .session_cleanups
        .get("term-w1")
        .ok_or("final cleanup record")?;
    assert!(!final_record.closed);
    assert!(final_record.launch.is_none());
    assert!(final_record.legacy_recovery_blocked);
    assert!(
        final_record
            .events
            .iter()
            .any(|event| event.outcome == "skipped:workspace_ownership_unverified"),
        "{:?}",
        final_record.events
    );
    assert!(dispatcher.commands.closed_workspaces.borrow().is_empty());
    Ok(())
}
