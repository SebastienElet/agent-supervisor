use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use agent_supervisor_domain::{AdapterId, NonEmptyText, PullRequest, RepositoryId, Timestamp};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::command::{
    CommandOutput, SystemJsonCommandRunner, TextCommandRunner,
};
use agent_supervisor_runtime::{
    observations::Observations,
    run::{
        BlockedConfig, DisabledWakeupDispatcher, RunError, RunPassOptions, RunPolicies,
        WakeupDispatcher, WakeupOutcome,
        dispatch::{DispatchCommand, WorkflowDispatcher},
        execute_run_pass_with_self_update_runner, run_pass_with_planning,
    },
    self_update::{SelfUpdateRunConfig, SelfUpdateRunner, SelfUpdateStatus},
};
use agent_supervisor_store::{
    derive_decision_id,
    session_events::SessionEventConfig,
    store::{DecisionKind, DecisionRecord, DecisionStatus, RunLockAcquisition, StateStore},
};
use serde_json::{Value, json};

use super::*;
use crate::dispatch::dispatch_support::{Harness, REPO, SHA, TestResult, WORK};

fn run_git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let output = command
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-C"])
        .arg(dir)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn init_repo(dir: &Path, origin: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(dir)?;
    run_git(dir, &["init", "-b", "main"])?;
    run_git(dir, &["config", "user.name", "Test User"])?;
    run_git(dir, &["config", "user.email", "test@example.com"])?;
    if let Some(origin) = origin {
        run_git(dir, &["remote", "add", "origin", origin])?;
    }
    fs::write(dir.join("README.md"), "initial\n")?;
    run_git(dir, &["add", "README.md"])?;
    run_git(dir, &["commit", "-m", "initial"])?;
    Ok(())
}

struct RealGitHerdrCommands {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    create_error: String,
    opened_path: RefCell<Option<PathBuf>>,
    has_agent: Cell<bool>,
    seq: Cell<u64>,
    status: RefCell<String>,
    agent: RefCell<String>,
}

impl RealGitHerdrCommands {
    fn new(create_error: String) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            create_error,
            opened_path: RefCell::new(None),
            has_agent: Cell::new(false),
            seq: Cell::new(1),
            status: RefCell::new("idle".to_owned()),
            agent: RefCell::new("codex".to_owned()),
        }
    }

    fn herdr_worktree_open_calls(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "herdr"
                    && args.first().map(String::as_str) == Some("worktree")
                    && args.get(1).map(String::as_str) == Some("open")
            })
            .count()
    }
}

impl DispatchCommand for RealGitHerdrCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => {
                let Some(path) = self.opened_path.borrow().clone() else {
                    return Ok(json!({
                        "result": {
                            "snapshot": {
                                "workspaces": [],
                                "panes": [],
                                "agents": []
                            }
                        }
                    }));
                };
                let agent_value = if self.has_agent.get() {
                    json!(*self.agent.borrow())
                } else {
                    Value::Null
                };
                Ok(json!({
                    "result": {
                        "snapshot": {
                            "workspaces": [{
                                "workspace_id": "w1",
                                "worktree": {"checkout_path": path.to_string_lossy()}
                            }],
                            "panes": [{
                                "workspace_id": "w1",
                                "terminal_id": "term-1",
                                "pane_id": "pane-1"
                            }],
                            "agents": [{
                                "terminal_id": "term-1",
                                "pane_id": "pane-1",
                                "agent": agent_value,
                                "agent_status": *self.status.borrow(),
                                "state_change_seq": self.seq.get(),
                                "completion_seq": Value::Null
                            }]
                        }
                    }
                }))
            }
            ("herdr", ["worktree", "create", ..]) => Err(RunError::WakeupDispatch {
                message: self.create_error.clone(),
            }),
            ("herdr", ["worktree", "open", ..]) => {
                let path = words
                    .windows(2)
                    .find_map(|pair| match pair {
                        ["--path", path] => Some(PathBuf::from(path)),
                        _ => None,
                    })
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: "expected --path on worktree open".to_owned(),
                    })?;
                *self.opened_path.borrow_mut() = Some(path);
                Ok(json!({
                    "result": {
                        "type": "worktree_opened",
                        "workspace": {"workspace_id": "w1"},
                        "root_pane": {"pane_id": "pane-1"},
                        "already_open": false
                    }
                }))
            }
            ("herdr", ["agent", "start", ..]) => {
                self.has_agent.set(true);
                if let Some(kind) = words.windows(2).find_map(|pair| match pair {
                    ["--kind", kind] => Some(*kind),
                    _ => None,
                }) {
                    kind.clone_into(&mut self.agent.borrow_mut());
                }
                Ok(json!({"result": {}}))
            }
            ("herdr", ["agent", "prompt", "pane-1", ..]) => {
                self.seq.set(self.seq.get() + 1);
                "working".clone_into(&mut self.status.borrow_mut());
                Ok(json!({"result": {}}))
            }
            ("gh", ["issue", "view", ..]) => Ok(json!({
                "number": 1,
                "title": "Implement result",
                "body": "Neutral task body",
                "url": "https://github.com/acme-corp/service/issues/1"
            })),
            ("gh", ["pr", "list", ..]) => Ok(json!([])),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        if program == "git" {
            return SystemJsonCommandRunner {
                timeout: Duration::from_secs(10),
            }
            .run_text(program, args)
            .map_err(|message| RunError::WakeupDispatch { message });
        }
        Err(RunError::WakeupDispatch {
            message: format!("unexpected text command {program} {args:?}"),
        })
    }
}

fn dispatch_config_with_repo(
    h: &Harness,
    checkout: PathBuf,
) -> Result<agent_supervisor_runtime::run::dispatch::DispatchConfig, Box<dyn std::error::Error>> {
    let mut config = h.config()?;
    config
        .repositories
        .get_mut(&RepositoryId::parse(REPO)?)
        .ok_or("repo config")?
        .checkout = checkout;
    Ok(config)
}

#[test]
fn colliding_checkout_on_different_branch_is_not_reopened_and_parks_ticket() -> TestResult {
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
    let colliding = h.root.join("issue-1-workflow");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "fix/fixture-42-follow-up",
            &colliding.to_string_lossy(),
        ],
    )?;
    fs::write(colliding.join("local-note.txt"), "keep untouched\n")?;
    let before_head = run_git(&colliding, &["rev-parse", "HEAD"])?;

    let commands = RealGitHerdrCommands::new(format!(
        "worktree_create_failed: fatal: '{}' already exists",
        colliding.display()
    ));
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config_with_repo(&h, main_repo)?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;

    assert_eq!(outcome, WakeupOutcome::Skipped);
    assert_eq!(dispatcher.commands.herdr_worktree_open_calls(), 0);
    assert!(dispatcher.commands.opened_path.borrow().is_none());
    assert!(dispatcher.commands.calls.borrow().iter().all(|(_, args)| {
        args.get(1)
            .is_none_or(|sub| sub != "start" && sub != "prompt")
    }));
    assert_eq!(
        run_git(&colliding, &["branch", "--show-current"])?,
        "fix/fixture-42-follow-up"
    );
    assert_eq!(run_git(&colliding, &["rev-parse", "HEAD"])?, before_head);
    assert_eq!(
        fs::read_to_string(colliding.join("local-note.txt"))?,
        "keep untouched\n"
    );

    let persisted = lock.load_state()?.ok_or("persisted state")?;
    let decision = persisted
        .decisions()
        .iter()
        .find(|decision| decision.id().as_str() == h.candidate.id)
        .ok_or("parked decision")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    let reason = decision
        .transitions()
        .last()
        .and_then(|transition| transition.reason())
        .map(NonEmptyText::as_str)
        .ok_or("transition reason")?;
    assert!(
        reason.contains(&colliding.to_string_lossy().into_owned()),
        "{reason}"
    );
    assert!(reason.contains("fix/fixture-42-follow-up"), "{reason}");
    assert!(reason.contains("issue-1-workflow"), "{reason}");
    assert!(!persisted.planning().executions.contains_key(WORK));
    Ok(())
}

#[derive(Clone, Copy)]
enum CollisionMismatchCase {
    WrongRepo,
    DetachedHead,
    MissingOrigin,
    RegularFile,
}

impl CollisionMismatchCase {
    const fn label(self) -> &'static str {
        match self {
            Self::WrongRepo => "wrong_repo",
            Self::DetachedHead => "detached_head",
            Self::MissingOrigin => "missing_origin",
            Self::RegularFile => "regular_file",
        }
    }
}

#[test]
fn colliding_checkout_rejects_wrong_repo_detached_head_unverifiable_origin_and_non_directory()
-> TestResult {
    for case in [
        CollisionMismatchCase::WrongRepo,
        CollisionMismatchCase::DetachedHead,
        CollisionMismatchCase::MissingOrigin,
        CollisionMismatchCase::RegularFile,
    ] {
        let mode = case.label();
        let mut h = Harness::new(false)?;
        let main_repo = h.root.join("repo");
        init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
        let colliding = h.root.join(format!("collision-{mode}"));
        let expected_reason_fragment = match case {
            CollisionMismatchCase::WrongRepo => {
                init_repo(&colliding, Some("git@github.com:other-org/other-repo.git"))?;
                run_git(&colliding, &["checkout", "-b", "issue-1-workflow"])?;
                "does not belong to acme-corp/service"
            }
            CollisionMismatchCase::DetachedHead => {
                run_git(
                    &main_repo,
                    &[
                        "worktree",
                        "add",
                        "--detach",
                        &colliding.to_string_lossy(),
                        "HEAD",
                    ],
                )?;
                "detached HEAD"
            }
            CollisionMismatchCase::MissingOrigin => {
                init_repo(&colliding, None)?;
                run_git(&colliding, &["checkout", "-b", "issue-1-workflow"])?;
                "repository could not be verified"
            }
            CollisionMismatchCase::RegularFile => {
                fs::write(&colliding, "blocking file\n")?;
                "not an accessible checkout directory"
            }
        };

        let commands = RealGitHerdrCommands::new(format!(
            "worktree_create_failed: fatal: '{}' already exists",
            colliding.display()
        ));
        let dispatcher = WorkflowDispatcher {
            config: dispatch_config_with_repo(&h, main_repo)?,
            commands,
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        let lock = h.lock()?;
        let (outcome, _) = dispatcher.dispatch_planned(
            &lock,
            &mut h.state,
            &h.batch,
            &[h.candidate.clone()],
            &h.policy,
        )?;
        assert_eq!(outcome, WakeupOutcome::Skipped, "mode={mode}");
        assert_eq!(
            dispatcher.commands.herdr_worktree_open_calls(),
            0,
            "mode={mode}"
        );
        let persisted = lock.load_state()?.ok_or("persisted state")?;
        let decision = persisted
            .decisions()
            .iter()
            .find(|decision| decision.id().as_str() == h.candidate.id)
            .ok_or("parked decision")?;
        assert_eq!(
            decision.status(),
            DecisionStatus::AwaitingHuman,
            "mode={mode}"
        );
        let reason = decision
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .map(NonEmptyText::as_str)
            .ok_or("transition reason")?;
        assert!(
            reason.contains(expected_reason_fragment),
            "mode={mode}: {reason}"
        );
    }
    Ok(())
}

#[test]
fn colliding_checkout_on_expected_branch_and_repo_is_reused_and_prompted() -> TestResult {
    for error_template in [
        "worktree_create_failed: fatal: '{path}' already exists",
        "worktree_create_failed: fatal: 'issue-1-workflow' is already used by worktree at '{path}'",
    ] {
        let mut h = Harness::new(false)?;
        let main_repo = h.root.join("repo");
        init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
        let matching = h.root.join("issue-1-workflow");
        init_repo(&matching, Some("git@github.com:acme-corp/service.git"))?;
        run_git(&matching, &["checkout", "-b", "issue-1-workflow"])?;

        let commands = RealGitHerdrCommands::new(
            error_template.replace("{path}", &matching.to_string_lossy()),
        );
        let dispatcher = WorkflowDispatcher {
            config: dispatch_config_with_repo(&h, main_repo)?,
            commands,
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        let lock = h.lock()?;
        let (outcome, _) = dispatcher.dispatch_planned(
            &lock,
            &mut h.state,
            &h.batch,
            &[h.candidate.clone()],
            &h.policy,
        )?;

        assert_eq!(outcome, WakeupOutcome::Sent);
        assert_eq!(dispatcher.commands.herdr_worktree_open_calls(), 1);
        assert_eq!(
            dispatcher.commands.opened_path.borrow().as_deref(),
            Some(matching.as_path())
        );
        assert!(
            h.state
                .planning()
                .executions
                .get(WORK)
                .is_some_and(|execution| execution.verified)
        );
    }
    Ok(())
}

#[test]
fn parked_review_request_from_worktree_collision_is_not_auto_resumed() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow = fs::read_to_string(h.root.join("config.toml"))?.replace(
        "\"ticket_ready\", \"ci_failed\", \"resume\"",
        "\"ticket_ready\", \"ci_failed\", \"resume\", \"review_requested\"",
    );
    fs::write(h.root.join("config.toml"), workflow)?;
    h.config()?.configure_policy(&mut h.policy)?;

    let pr: PullRequest = serde_json::from_value(json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": "Implement result",
        "state": "open",
        "is_draft": false,
        "head_sha": SHA,
        "author": "teammate",
        "requested_reviewers": ["work-bot"],
        "updated_at": "2026-12-15T14:00:00Z",
        "ci_runs": [],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": []
    }))?;
    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    *adapter_value.get_mut("tickets").ok_or("tickets")? = json!([]);
    *adapter_value.get_mut("pull_requests").ok_or("prs")? = json!([pr]);
    let adapter: agent_supervisor_domain::AdapterResult = serde_json::from_value(adapter_value)?;

    let source = Source(adapter);
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &Herdr,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    let kind = DecisionKind::parse("review_requested")?;
    let events = vec![pr.head_event_id()];
    let review_id = derive_decision_id(&kind, &events)?;
    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    if state.active_decision(&review_id).is_none() {
        state.insert_pending_decision(DecisionRecord::new_pending(
            review_id.clone(),
            kind,
            events,
            NonEmptyText::parse("Review requested")?,
            Timestamp::parse("2026-12-15T14:00:00Z")?,
        )?)?;
    }
    state.await_decision_human(
        &review_id,
        Timestamp::parse("2026-12-15T14:01:00Z")?,
        NonEmptyText::parse(
            "colliding worktree checkout '/tmp/wt' is on branch 'other' instead of expected branch 'issue-1-workflow'; resolve or remove it before relaunch",
        )?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &Herdr,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(report.sent_decisions.is_empty());
    let persisted = h.store.load_state()?.ok_or("state")?;
    let review = persisted
        .find_decision(&review_id)
        .ok_or("review decision")?;
    assert_eq!(review.status(), DecisionStatus::AwaitingHuman);
    Ok(())
}

struct SimulatedUpdater {
    store: StateStore,
    observed_lock_busy: AtomicBool,
    observed_update_lock_busy: AtomicBool,
    build_calls: AtomicUsize,
}

impl SelfUpdateRunner for SimulatedUpdater {
    fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        let output = command
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["-C"])
            .arg(root)
            .args(args)
            .output()
            .map_err(|err| err.to_string())?;
        Ok(CommandOutput {
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn build_release(&self, root: &Path) -> Result<CommandOutput, String> {
        self.build_calls.fetch_add(1, Ordering::SeqCst);
        if matches!(
            self.store.try_acquire_run_lock(),
            Ok(RunLockAcquisition::Busy)
        ) {
            self.observed_lock_busy.store(true, Ordering::SeqCst);
        }
        if matches!(
            agent_supervisor_runtime::self_update::try_acquire_lock(self.store.paths()),
            Ok(agent_supervisor_runtime::self_update::SelfUpdateLockAcquisition::Busy)
        ) {
            self.observed_update_lock_busy.store(true, Ordering::SeqCst);
        }
        let binary = root.join("target/release/agent-supervisor");
        if let Some(parent) = binary.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        fs::write(&binary, "#!/bin/sh\necho 'agent-supervisor 2.0.0-sim'\n")
            .map_err(|err| err.to_string())?;
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn verify_binary(&self, _binary: &Path) -> Result<(), String> {
        Ok(())
    }
}

fn setup_self_update_repo(
    root: &Path,
) -> Result<(PathBuf, PathBuf, String), Box<dyn std::error::Error>> {
    let remote = root.join("self-update-remote.git");
    fs::create_dir_all(&remote)?;
    run_git(&remote, &["init", "--bare", "-b", "main"])?;
    let checkout = root.join("self-update-checkout");
    init_repo(&checkout, Some(&remote.to_string_lossy()))?;
    run_git(&checkout, &["push", "-u", "origin", "main"])?;

    let pusher = root.join("self-update-pusher");
    run_git(
        root,
        &[
            "clone",
            &remote.to_string_lossy(),
            &pusher.to_string_lossy(),
        ],
    )?;
    run_git(&pusher, &["config", "user.name", "Test User"])?;
    run_git(&pusher, &["config", "user.email", "test@example.com"])?;
    fs::write(pusher.join("README.md"), "updated\n")?;
    run_git(&pusher, &["add", "README.md"])?;
    run_git(&pusher, &["commit", "-m", "release 2.0.0"])?;
    run_git(&pusher, &["push", "origin", "main"])?;
    let after_head = run_git(&pusher, &["rev-parse", "HEAD"])?;

    let installed = root.join("installed-supervisor");
    fs::write(&installed, "#!/bin/sh\necho 'agent-supervisor 1.0.0'\n")?;
    Ok((checkout, installed, after_head))
}

fn pass_options<'a>(
    planning: &'a agent_supervisor_runtime::plan::PlanPolicy,
    wakeup: &'a WakeupPolicy,
    self_update: Option<&'a SelfUpdateRunConfig>,
) -> RunPassOptions<'a> {
    RunPassOptions {
        planning,
        cleanup: None,
        incidents: None,
        self_update,
        worktree_overlaps: None,
        loop_detection: None,
        outcome_metrics: None,
        policy: wakeup,
        blocked_config: BlockedConfig::default(),
        blocked_scope: None,
        budget_policy: None,
        session_events: SessionEventConfig::default(),
    }
}

fn assert_live_pass_updater_case(dispatch_fails: bool) -> TestResult {
    let h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
    let create_error = if dispatch_fails {
        "worktree_create_failed: fatal: a branch named 'issue-1-workflow' already exists".to_owned()
    } else {
        let colliding = h.root.join("issue-1-workflow");
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "fix/fixture-42-follow-up",
                &colliding.to_string_lossy(),
            ],
        )?;
        format!(
            "worktree_create_failed: fatal: '{}' already exists",
            colliding.display()
        )
    };

    let (update_checkout, installed, after_head) = setup_self_update_repo(&h.root)?;
    let self_update_cfg = SelfUpdateRunConfig {
        checkout: Some(update_checkout),
        current_exe: Some(installed),
        git_timeout: Duration::from_secs(10),
        build_timeout: Duration::from_secs(10),
    };
    let updater = SimulatedUpdater {
        store: h.store.clone(),
        observed_lock_busy: AtomicBool::new(false),
        observed_update_lock_busy: AtomicBool::new(false),
        build_calls: AtomicUsize::new(0),
    };
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config_with_repo(&h, main_repo)?,
        commands: RealGitHerdrCommands::new(create_error),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let source = Source(h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone());
    let wakeup = WakeupPolicy::default();
    execute_run_pass_with_self_update_runner(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &Herdr,
        &[&source],
        &Quota,
        &dispatcher,
        None,
        pass_options(&h.policy, &wakeup, None),
    )
    .result?;

    let outcome = execute_run_pass_with_self_update_runner(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &Herdr,
        &[&source],
        &Quota,
        &dispatcher,
        Some(&updater),
        pass_options(&h.policy, &wakeup, Some(&self_update_cfg)),
    );

    assert_eq!(dispatcher.commands.herdr_worktree_open_calls(), 0);
    assert!(!updater.observed_lock_busy.load(Ordering::SeqCst));
    assert!(updater.observed_update_lock_busy.load(Ordering::SeqCst));
    assert_eq!(updater.build_calls.load(Ordering::SeqCst), 1);
    let update = outcome.self_update.as_ref().ok_or("expected self_update")?;
    assert_eq!(update.status, SelfUpdateStatus::Updated, "{update:?}");
    assert_eq!(update.to_commit.as_deref(), Some(after_head.as_str()));

    let observations = Observations::load(h.store.paths())?;
    let last_pass = observations.passes.last().ok_or("last pass")?;
    assert_eq!(last_pass.self_update.as_ref(), Some(update));
    if dispatch_fails {
        assert!(matches!(
            &outcome.result,
            Err(RunError::WakeupDispatch { message })
                if message.contains("a branch named 'issue-1-workflow' already exists")
        ));
        assert_eq!(last_pass.outcome, "failed");
        assert!(last_pass.failed_wakeup);
    } else {
        let report = outcome.result?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(report.self_update.as_ref(), Some(update));
        assert_eq!(last_pass.outcome, "evaluated");
        let persisted = h.store.load_state()?.ok_or("state")?;
        assert!(
            persisted
                .decisions()
                .iter()
                .any(|decision| decision.status() == DecisionStatus::AwaitingHuman)
        );
    }
    Ok(())
}

#[test]
fn live_pass_runs_simulated_updater_on_colliding_checkout_and_on_worktree_dispatch_error()
-> TestResult {
    assert_live_pass_updater_case(false)?;
    assert_live_pass_updater_case(true)?;
    Ok(())
}
