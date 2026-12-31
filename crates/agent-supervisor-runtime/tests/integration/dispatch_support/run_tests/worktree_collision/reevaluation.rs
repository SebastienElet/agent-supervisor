use agent_supervisor_domain::{ErrorCode, Forge, HerdrId, NonEmptyText, RepositoryId};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::{
    inspection::read_snapshot_at, observations::Observations, run::RunStatus,
};
use agent_supervisor_store::{
    cleanup::{SessionCleanup, WorkspaceLaunch},
    planning::WorktreeCollision,
    store::{DecisionId, DecisionKind, DecisionRecord, HumanDecisionContext, MachineState},
};

use super::{
    super::worktree_prep_support::{
        RealGitHerdr, github_adapter_with_issues_and_prs, issue_json,
        write_worktree_workflow_config,
    },
    *,
};
use crate::dispatch::dispatch_support::REPO;

struct ManagedRecoveryCommands {
    inner: RealGitHerdrCommands,
    worktrees_root: PathBuf,
    created_path: RefCell<Option<PathBuf>>,
    active_workspace_status: RefCell<Option<(PathBuf, String)>>,
    closed_workspaces: RefCell<Vec<String>>,
}

impl ManagedRecoveryCommands {
    fn new(worktrees_root: PathBuf) -> Self {
        Self {
            inner: RealGitHerdrCommands::new(String::new()),
            worktrees_root,
            created_path: RefCell::new(None),
            active_workspace_status: RefCell::new(None),
            closed_workspaces: RefCell::new(Vec::new()),
        }
    }
}

impl DispatchCommand for ManagedRecoveryCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => {
                if let Some((path, status)) = self.active_workspace_status.borrow().clone() {
                    return Ok(json!({
                        "result": {
                            "snapshot": {
                                "workspaces": [{
                                    "workspace_id": "w-old",
                                    "worktree": {"checkout_path": path.to_string_lossy()}
                                }],
                                "panes": [{
                                    "workspace_id": "w-old",
                                    "terminal_id": "term-old",
                                    "pane_id": "pane-old"
                                }],
                                "agents": [{
                                    "terminal_id": "term-old",
                                    "pane_id": "pane-old",
                                    "agent": "codex",
                                    "agent_status": status,
                                    "state_change_seq": 1,
                                    "completion_seq": Value::Null
                                }]
                            }
                        }
                    }));
                }
                self.inner.run(program, args)
            }
            ("herdr", ["workspace", "close", ws_id]) => {
                self.closed_workspaces
                    .borrow_mut()
                    .push((*ws_id).to_owned());
                *self.active_workspace_status.borrow_mut() = None;
                Ok(json!({"result": {"type": "ok"}}))
            }
            ("herdr", ["worktree", "create", ..]) => {
                let cwd = flag_value(&words, "--cwd").ok_or_else(|| RunError::WakeupDispatch {
                    message: "missing --cwd".to_owned(),
                })?;
                let branch =
                    flag_value(&words, "--branch").ok_or_else(|| RunError::WakeupDispatch {
                        message: "missing --branch".to_owned(),
                    })?;
                let target = self.worktrees_root.join(branch);
                if target.exists() {
                    return Err(RunError::WakeupDispatch {
                        message: format!(
                            "worktree_create_failed: fatal: '{}' already exists",
                            target.display()
                        ),
                    });
                }
                run_git(
                    PathBuf::from(cwd).as_path(),
                    &["worktree", "add", "-b", branch, &target.to_string_lossy()],
                )
                .map_err(|err| RunError::WakeupDispatch {
                    message: format!("worktree_create_failed: {err}"),
                })?;
                *self.created_path.borrow_mut() = Some(target.clone());
                *self.inner.opened_path.borrow_mut() = Some(target);
                Ok(json!({
                    "result": {
                        "type": "worktree_created",
                        "workspace": {"workspace_id": "w1"},
                        "root_pane": {"pane_id": "pane-1"}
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

fn seed_managed_cleanup(state: &mut MachineState, checkout: PathBuf, branch: &str) -> TestResult {
    let launch = WorkspaceLaunch {
        workspace: HerdrId::parse("w-old")?,
        root_pane: HerdrId::parse("pane-old")?,
        checkout,
        runtime: agent_supervisor_domain::HerdrRuntime::Tui,
        legacy_agent_name: None,
        repository: RepositoryId::parse(REPO)?,
        forge: Forge::Github,
        branch: branch.to_owned(),
    };
    state.planning_mut().session_cleanups.insert(
        "term-old".to_owned(),
        SessionCleanup::new(WORK.to_owned(), Some(launch)),
    );
    Ok(())
}

#[test]
fn leftover_managed_worktree_on_another_branch_is_removed_with_local_branch_and_starts_fresh()
-> TestResult {
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
    let worktrees = h.root.join("worktrees");
    fs::create_dir_all(&worktrees)?;
    let leftover = worktrees.join("issue-1-workflow");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "fix/demo",
            &leftover.to_string_lossy(),
        ],
    )?;
    fs::write(leftover.join("unpushed.txt"), "disposable work\n")?;
    run_git(&leftover, &["add", "unpushed.txt"])?;
    run_git(&leftover, &["commit", "-m", "local only commit"])?;

    seed_managed_cleanup(&mut h.state, leftover.clone(), "issue-1-workflow")?;
    h.save_state()?;

    let dispatcher = dispatcher_with(
        dispatch_config_with_checkout(&h, main_repo.clone())?,
        ManagedRecoveryCommands::new(worktrees),
    );
    let lock = h.lock()?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        std::slice::from_ref(&h.candidate),
        &h.policy,
    )?;
    lock.release()?;

    assert_eq!(outcome, WakeupOutcome::Sent);
    assert_eq!(
        run_git(&leftover, &["branch", "--show-current"])?,
        "issue-1-workflow"
    );
    assert!(!leftover.join("unpushed.txt").exists());
    let branches = run_git(&main_repo, &["branch", "--list", "fix/demo"])?;
    assert!(
        branches.trim().is_empty(),
        "expected fix/demo deleted: {branches}"
    );
    assert!(
        h.state
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman)
    );
    assert!(
        h.state
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|exec| exec.verified)
    );
    Ok(())
}

#[test]
fn managed_worktree_with_working_agent_and_primary_checkout_are_never_removed() -> TestResult {
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
    let worktrees = h.root.join("worktrees");
    fs::create_dir_all(&worktrees)?;
    let busy_wt = worktrees.join("issue-1-workflow");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "fix/busy",
            &busy_wt.to_string_lossy(),
        ],
    )?;
    fs::write(busy_wt.join("wip.txt"), "active work\n")?;
    seed_managed_cleanup(&mut h.state, busy_wt.clone(), "issue-1-workflow")?;

    let commands = ManagedRecoveryCommands::new(worktrees);
    *commands.active_workspace_status.borrow_mut() = Some((busy_wt.clone(), "working".to_owned()));
    let dispatcher = dispatcher_with(
        dispatch_config_with_checkout(&h, main_repo.clone())?,
        commands,
    );
    let lock = h.lock()?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        std::slice::from_ref(&h.candidate),
        &h.policy,
    )?;
    lock.release()?;

    assert_eq!(outcome, WakeupOutcome::Skipped);
    assert!(busy_wt.join("wip.txt").exists());
    assert!(dispatcher.commands.closed_workspaces.borrow().is_empty());
    assert!(
        h.state
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman)
    );

    let mut h_primary = Harness::new(false)?;
    run_git(&main_repo, &["checkout", "-b", "other-primary"])?;
    fs::write(main_repo.join("primary.txt"), "keep primary\n")?;
    seed_managed_cleanup(&mut h_primary.state, main_repo.clone(), "issue-1-workflow")?;
    let primary_dispatcher = dispatcher_with(
        dispatch_config_with_checkout(&h_primary, main_repo.clone())?,
        RealGitHerdrCommands::new(format!(
            "worktree_create_failed: fatal: '{}' already exists",
            main_repo.display()
        )),
    );
    let lock = h_primary.lock()?;
    let mut diagnostics = Vec::new();
    let (primary_outcome, _) = primary_dispatcher.dispatch_planned_with_diagnostics(
        &lock,
        &mut h_primary.state,
        &h_primary.batch,
        std::slice::from_ref(&h_primary.candidate),
        &h_primary.policy,
        &mut diagnostics,
    )?;
    lock.release()?;
    assert_eq!(primary_outcome, WakeupOutcome::Skipped);
    assert!(main_repo.join("primary.txt").exists());
    assert!(
        h_primary
            .state
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman)
    );
    Ok(())
}

#[test]
fn state_from_previous_version_with_parked_collision_and_inferred_question_recovers_on_first_pass()
-> TestResult {
    let h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
    let worktrees = h.root.join("worktrees");
    fs::create_dir_all(&worktrees)?;
    let leftover = worktrees.join("issue-1-workflow");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "fix/legacy-branch",
            &leftover.to_string_lossy(),
        ],
    )?;

    let commands = ManagedRecoveryCommands::new(worktrees);
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo)?, commands);
    let source = h.github_source()?;

    run_pass_at(&h, minute_ts(14, 0)?, &Herdr, &[&source], &dispatcher)?;

    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let ticket_decision = state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "issue_start")
        .ok_or("issue_start")?
        .clone();
    let ticket_id = ticket_decision.id().clone();
    state.await_decision_human(
        &ticket_id,
        minute_ts(14, 1)?,
        NonEmptyText::parse(format!(
            "colliding worktree checkout '{}' is on branch 'fix/legacy-branch' instead of expected branch 'issue-1-workflow'; resolve or remove it before relaunch",
            leftover.display()
        ))?,
    )?;
    state.planning_mut().worktree_collisions.insert(
        ticket_id.clone(),
        WorktreeCollision {
            checkout_path: leftover.clone(),
            forge: Forge::Github,
            repository: RepositoryId::parse(REPO)?,
            expected_branch: NonEmptyText::parse("issue-1-workflow")?,
        },
    );
    seed_managed_cleanup(&mut state, leftover.clone(), "issue-1-workflow")?;

    let legacy_q_id = DecisionId::parse("agent-question-legacy-inferred")?;
    let legacy_q = DecisionRecord::new_pending(
        legacy_q_id.clone(),
        DecisionKind::parse("agent_question")?,
        ticket_decision.event_ids().to_vec(),
        NonEmptyText::parse("Agent asked an inferred question")?,
        minute_ts(14, 1)?,
    )?;
    state.insert_pending_decision(legacy_q)?;
    let legacy_ctx: HumanDecisionContext = serde_json::from_value(json!({
        "work_id": WORK,
        "question": "Legacy inferred question without explicit flag?"
    }))?;
    assert!(!legacy_ctx.explicit);
    state.set_decision_human_context(&legacy_q_id, legacy_ctx)?;
    state.await_decision_human(
        &legacy_q_id,
        minute_ts(14, 1)?,
        NonEmptyText::parse("Awaiting operator")?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    let recovered = run_pass_at(&h, minute_ts(14, 2)?, &Herdr, &[&source], &dispatcher)?;
    assert_eq!(recovered.sent_decisions, vec![ticket_id]);
    let after = h.store.load_state()?.ok_or("state after recovery")?;
    assert!(after.planning().worktree_collisions.is_empty());
    assert_eq!(
        after
            .historical_decision(&legacy_q_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    assert!(
        after
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman)
    );
    assert_eq!(
        run_git(&leftover, &["branch", "--show-current"])?,
        "issue-1-workflow"
    );
    Ok(())
}

fn create_prunable_worktree(
    main_repo: &std::path::Path,
    worktrees: &std::path::Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let prunable_wt = worktrees.join("issue-1-workflow");
    fs::create_dir_all(worktrees)?;
    run_git(
        main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "issue-1-workflow",
            &prunable_wt.to_string_lossy(),
        ],
    )?;
    fs::write(prunable_wt.join("leftover.txt"), "stale partial cleanup\n")?;
    fs::remove_file(prunable_wt.join(".git"))?;
    assert!(prunable_wt.is_dir() && !prunable_wt.join(".git").exists());
    let before_list = run_git(main_repo, &["worktree", "list", "--porcelain"])?;
    assert!(
        before_list.contains("prunable"),
        "expected prunable worktree before pass: {before_list}"
    );
    Ok(prunable_wt)
}

fn assert_prunable_worktree_recovery(keep_open_herdr_workspace: bool) -> TestResult {
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    let worktrees = h.root.join("worktrees");
    init_repo(&main_repo, Some(&format!("git@github.com:{REPO}.git")))?;
    let head = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    write_worktree_workflow_config(&mut h, 2, false, false)?;
    let prunable_wt = create_prunable_worktree(&main_repo, &worktrees)?;

    let herdr = RealGitHerdr::new(worktrees, "issue-1-workflow", &head);
    if keep_open_herdr_workspace {
        herdr
            .state
            .borrow_mut()
            .workspaces
            .push(RealGitHerdr::workspace_entry(
                "w-old",
                prunable_wt.clone(),
                Some("codex"),
                "done",
            ));
    }
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo.clone())?, herdr);
    let empty = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([]),
    )?);
    let source = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_json(&h, 1)?]),
        json!([]),
    )?);
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&empty],
        &dispatcher,
    )?;

    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    seed_managed_cleanup(&mut state, prunable_wt.clone(), "issue-1-workflow")?;
    lock.save_state(&state)?;
    lock.release()?;

    let pass = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(pass.status, RunStatus::Evaluated);
    assert_eq!(pass.sent_decisions.len(), 1);
    assert!(prunable_wt.join(".git").exists() && !prunable_wt.join("leftover.txt").exists());
    assert_eq!(
        run_git(&prunable_wt, &["branch", "--show-current"])?,
        "issue-1-workflow"
    );
    let after_list = run_git(&main_repo, &["worktree", "list", "--porcelain"])?;
    assert!(
        !after_list.contains("prunable"),
        "unexpected prunable worktree: {after_list}"
    );
    let persisted = h.store.load_state()?.ok_or("state after recovery")?;
    assert!(
        persisted
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|exec| exec.verified)
    );
    let observations = Observations::load(h.store.paths())?;
    let last_pass = observations.passes.last().ok_or("last pass")?;
    assert_eq!(last_pass.outcome, "evaluated");
    assert!(!last_pass.failed_wakeup);
    if keep_open_herdr_workspace {
        assert_eq!(
            dispatcher
                .commands
                .count_calls("herdr", &["workspace", "close"]),
            1
        );
    }
    Ok(())
}

#[test]
fn prunable_recorded_worktree_with_leftover_files_is_pruned_removed_and_recreated() -> TestResult {
    assert_prunable_worktree_recovery(false)?;
    assert_prunable_worktree_recovery(true)
}

#[test]
fn worktree_removal_failure_isolates_candidate_without_failing_pass_or_degrading_other_candidates()
-> TestResult {
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    let worktrees = h.root.join("worktrees");
    init_repo(&main_repo, Some(&format!("git@github.com:{REPO}.git")))?;
    let head = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    write_worktree_workflow_config(&mut h, 2, false, false)?;

    let locked_wt = worktrees.join("issue-1-workflow");
    fs::create_dir_all(&worktrees)?;
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "issue-1-workflow",
            &locked_wt.to_string_lossy(),
        ],
    )?;
    fs::write(locked_wt.join("keep.txt"), "protected locked checkout\n")?;
    run_git(
        &main_repo,
        &["worktree", "lock", &locked_wt.to_string_lossy()],
    )?;

    let herdr = RealGitHerdr::new(worktrees, "issue-1-workflow", &head);
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo)?, herdr);
    let empty = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([]),
        json!([]),
    )?);
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&empty],
        &dispatcher,
    )?;

    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    seed_managed_cleanup(&mut state, locked_wt.clone(), "issue-1-workflow")?;
    lock.save_state(&state)?;
    lock.release()?;

    let mut issue_1 = issue_json(&h, 1)?;
    *issue_1
        .pointer_mut("/scheduling/priority")
        .ok_or("priority")? = json!("P0");
    let two_tickets = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_1, issue_json(&h, 2)?]),
        json!([]),
    )?);
    let pass = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&two_tickets],
        &dispatcher,
    )?;

    assert_eq!(pass.status, RunStatus::Evaluated);
    assert_eq!(pass.sent_decisions.len(), 1);
    assert!(locked_wt.join("keep.txt").exists());
    assert!(
        pass.partial_errors
            .iter()
            .any(|err| err.code().map(ErrorCode::as_str) == Some("dispatch_failed")),
        "{:?}",
        pass.partial_errors
    );
    let persisted = h.store.load_state()?.ok_or("state")?;
    assert!(
        persisted
            .planning()
            .executions
            .get(&format!("{REPO}#2"))
            .is_some_and(|exec| exec.verified)
    );
    assert!(!persisted.planning().executions.contains_key(WORK));
    assert!(!persisted.planning().retry_after.is_empty());

    let observations = Observations::load(h.store.paths())?;
    let last_pass = observations.passes.last().ok_or("last pass")?;
    assert_eq!(last_pass.outcome, "evaluated");
    assert!(!last_pass.failed_wakeup);

    let snapshot = read_snapshot_at(&h.store, Some("2026-12-15T14:03:00Z"))?;
    assert!(
        !snapshot
            .planned
            .items
            .iter()
            .any(|item| item.reason == Reason::Degraded),
        "single-candidate worktree removal failure must not degrade supervisor: {:?}",
        snapshot.planned.items
    );
    Ok(())
}
