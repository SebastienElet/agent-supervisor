use std::{
    cell::Cell,
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CommitSha, ConsumptionUnit,
    ErrorCode, ExternalId, HerdrId, NonEmptyText, PartialError, PartialErrorScope,
    PullRequestNumber, RepositoryId, SCHEMA_VERSION, SchedulingMetadata, Ticket, TicketInput,
    TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_forge::cleanup::{
    CleanupForgePort, CleanupPullRequest, CleanupPullRequestSummary, MergeCommit,
};
use agent_supervisor_planning::{Reason, RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    git::{GitRepositoryPort, GitWorktree},
    herdr::{
        ActiveWorktree, AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrError, HerdrSnapshot,
        HerdrSnapshotInput, HerdrWorkspacePort, SnapshotCounters, WorkspaceSummary,
        WorkspaceWorktree,
    },
    route::{CodexbarRunner, GuardWindow, Provider},
};
use agent_supervisor_runtime::{
    cleanup::{CleanupConfig, run_with_ports_and_unresolved},
    plan::PlanPolicy,
    run::{
        AdapterSource, BlockedConfig, BlockedScope, HerdrSource, KIND_DECLARED_BLOCKED,
        KIND_FINISHED_WITHOUT_PR, RunError, RunPassOptions, WakeupBatch, WakeupDispatcher,
        WakeupOutcome, execute_run_pass,
    },
};
use agent_supervisor_store::{
    planning::{CompletionConfirmation, Execution},
    session_events::SessionEventConfig,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunMode, StateStore,
    },
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-unresolved-ws-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct StubHerdr {
    snapshot: HerdrSnapshot,
    worktrees: Vec<ActiveWorktree>,
}

impl HerdrSource for StubHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Ok((self.snapshot.clone(), self.worktrees.clone()))
    }
}

struct StubGithubAdapter {
    tickets: Vec<Ticket>,
}

impl AdapterSource for StubGithubAdapter {
    fn configured_repositories(&self) -> Vec<RepositoryId> {
        RepositoryId::parse("acme-corp/service")
            .into_iter()
            .collect()
    }

    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at,
            api_consumption: ApiConsumption::new(
                ConsumptionUnit::Points,
                1,
                Some(4999),
                Some(5000),
                None,
            )
            .map_err(RunError::Validation)?,
            pull_requests: Vec::new(),
            tickets: self.tickets.clone(),
            partial_errors: Vec::new(),
        })
        .map_err(RunError::Validation)
    }
}

const CODEX_USAGE_OK: &str = include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json");
const CODEX_GUARD_OK: &str = include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json");

struct HealthyCodexbar;

impl CodexbarRunner for HealthyCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider == Provider::Codex {
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: CODEX_USAGE_OK.to_owned(),
                stderr: String::new(),
            })
        } else {
            Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned()))
        }
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        if provider == Provider::Codex && window == GuardWindow::Weekly {
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: CODEX_GUARD_OK.to_owned(),
                stderr: String::new(),
            })
        } else {
            Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned()))
        }
    }
}

struct CountingDispatcher {
    dispatches: Cell<usize>,
}

impl CountingDispatcher {
    const fn new() -> Self {
        Self {
            dispatches: Cell::new(0),
        }
    }
}

impl WakeupDispatcher for CountingDispatcher {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.dispatches.set(self.dispatches.get() + 1);
        Ok(WakeupOutcome::Sent)
    }
}

fn open_issue(id: &str, key: &str, title: &str) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(id)?,
        key: TicketKey::parse(key)?,
        title: NonEmptyText::parse(title)?,
        state: TicketState::parse("open")?,
        updated_at: Timestamp::parse("2026-12-20T10:00:00Z")?,
        coordinator: None,
        has_open_pull_request: false,
        scheduling: SchedulingMetadata {
            author: Some("acme-user".to_owned()),
            assignees: vec!["acme-user".to_owned()],
            complete: true,
            ..SchedulingMetadata::default()
        },
        comments: Vec::new(),
    })?)
}

fn trusted_policy() -> Result<PlanPolicy, Box<dyn Error>> {
    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        RepositoryId::parse("acme-corp/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("acme-user".to_owned()),
            active_cap: None,
        },
    );
    Ok(policy)
}

fn build_snapshot(
    w2_status: AgentStatus,
    w2_unresolved: bool,
) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), Box<dyn Error>> {
    let repo = RepositoryId::parse("acme-corp/service")?;
    let w1_id = HerdrId::parse("w1")?;
    let w2_id = HerdrId::parse("w2")?;
    let agents = vec![
        AgentSnapshot::new(AgentSnapshotInput {
            terminal_id: HerdrId::parse("term_0001")?,
            workspace_id: w1_id.clone(),
            tab_id: HerdrId::parse("w1:t1")?,
            pane_id: HerdrId::parse("w1:p1")?,
            agent: Some(NonEmptyText::parse("codex")?),
            status: AgentStatus::Working,
            focused: false,
            revision: 1,
            state_change_seq: 10,
            completion_seq: None,
            issue_key: Some(TicketKey::parse("acme-corp/service#11")?),
            repository: Some(repo.clone()),
        }),
        AgentSnapshot::new(AgentSnapshotInput {
            terminal_id: HerdrId::parse("term_0002")?,
            workspace_id: w2_id.clone(),
            tab_id: HerdrId::parse("w2:t1")?,
            pane_id: HerdrId::parse("w2:p1")?,
            agent: Some(NonEmptyText::parse("codex")?),
            status: w2_status,
            focused: false,
            revision: 2,
            state_change_seq: 20,
            completion_seq: Some(20),
            issue_key: (!w2_unresolved)
                .then(|| TicketKey::parse("acme-corp/service#22"))
                .transpose()?,
            repository: (!w2_unresolved).then_some(repo.clone()),
        }),
    ];
    let counters = SnapshotCounters {
        workspaces: 2,
        tabs: 2,
        panes: 2,
        agents: 2,
        idle: u64::from(w2_status == AgentStatus::Idle),
        working: 1 + u64::from(w2_status == AgentStatus::Working),
        blocked: u64::from(w2_status == AgentStatus::Blocked),
        done: u64::from(w2_status == AgentStatus::Done),
        unknown: u64::from(w2_status == AgentStatus::Unknown),
    };
    let mut snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: NonZeroU32::new(22).ok_or("protocol")?,
        counters,
        agents,
        active_issue_sessions: if w2_unresolved {
            vec![TicketKey::parse("acme-corp/service#11")?]
        } else {
            vec![
                TicketKey::parse("acme-corp/service#11")?,
                TicketKey::parse("acme-corp/service#22")?,
            ]
        },
    })?;
    if w2_unresolved {
        snapshot = snapshot.with_unresolved_workspaces(
            vec![w2_id.clone()],
            vec![PartialError::new(
                PartialErrorScope::HerdrWorkspace {
                    workspace_id: w2_id.clone(),
                },
                Some(ErrorCode::parse("herdr_git_command_timeout")?),
                NonEmptyText::parse(
                    "herdr workspace `w2` git command `config --local --get remote.origin.url` timed out after 2s",
                )?,
            )],
        );
    }
    let worktrees = vec![
        ActiveWorktree {
            workspace_id: w1_id,
            checkout_path: PathBuf::from("/tmp/ws1"),
            repo_root: Some(PathBuf::from("/tmp/repo")),
            agent_status: AgentStatus::Working,
            repository: Some(repo.clone()),
            issue_key: Some(TicketKey::parse("acme-corp/service#11")?),
        },
        ActiveWorktree {
            workspace_id: w2_id,
            checkout_path: PathBuf::from("/tmp/ws2"),
            repo_root: Some(PathBuf::from("/tmp/repo")),
            agent_status: if w2_unresolved {
                AgentStatus::Unknown
            } else {
                w2_status
            },
            repository: (!w2_unresolved).then_some(repo),
            issue_key: (!w2_unresolved)
                .then(|| TicketKey::parse("acme-corp/service#22"))
                .transpose()?,
        },
    ];
    Ok((snapshot, worktrees))
}

fn pass_options<'a>(
    policy: &'a PlanPolicy,
    wakeup_policy: &'a agent_supervisor_planning::wakeup::WakeupPolicy,
    scope: &'a BlockedScope,
) -> RunPassOptions<'a> {
    RunPassOptions {
        planning: policy,
        cleanup: None,
        incidents: None,
        self_update: None,
        worktree_overlaps: None,
        loop_detection: None,
        outcome_metrics: None,
        policy: wakeup_policy,
        blocked_config: BlockedConfig::default(),
        blocked_scope: Some(scope),
        budget_policy: None,
        session_events: SessionEventConfig::default(),
    }
}

fn seed_active_w2_work(
    store: &StateStore,
    issue_22: &Ticket,
) -> Result<(DecisionId, DecisionId), Box<dyn Error>> {
    let mut state: MachineState = store.load_state()?.ok_or("baseline state")?;
    let blocked_id = DecisionId::parse("blocked-term-0002")?;
    let finished_id = DecisionId::parse("finished_without_pr-00000000000000000000000000000001")?;
    let origin_id = DecisionId::parse("origin-issue-22")?;
    let t0 = Timestamp::parse("2026-12-20T10:00:00Z")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        origin_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![issue_22.event_id()],
        NonEmptyText::parse("Bound issue 22")?,
        t0.clone(),
    )?)?;
    state.mark_decision_sent_via(
        &origin_id,
        t0.clone(),
        agent_supervisor_store::store::DeliveryChannel::Direct,
    )?;
    state.planning_mut().executions.insert(
        "acme-corp/service#22".to_owned(),
        Execution {
            decision_id: origin_id.to_string(),
            workflow: "default".to_owned(),
            step: "implement".to_owned(),
            terminal_id: "term_0002".to_owned(),
            before_seq: 1,
            before_completion: Some(10),
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: Some(CompletionConfirmation {
                observed_at: t0.clone(),
                completion_seq: 20,
                confirmed: true,
            }),
            profile: None,
        },
    );
    state.insert_pending_decision(DecisionRecord::new_pending(
        blocked_id.clone(),
        DecisionKind::parse(KIND_DECLARED_BLOCKED)?,
        vec![agent_supervisor_domain::EventId::Herdr {
            terminal_id: HerdrId::parse("term_0002")?,
            status: AgentStatus::Blocked,
            state_change_seq: 20,
        }],
        NonEmptyText::parse("Herdr agent blocked")?,
        t0.clone(),
    )?)?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        finished_id.clone(),
        DecisionKind::parse(KIND_FINISHED_WITHOUT_PR)?,
        vec![issue_22.event_id()],
        NonEmptyText::parse("Agent finished without PR")?,
        t0,
    )?)?;
    let lock = match store.try_acquire_run_lock()? {
        agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) => lock,
        agent_supervisor_store::store::RunLockAcquisition::Busy => {
            return Err("lock unexpectedly busy".into());
        }
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok((blocked_id, finished_id))
}

#[test]
fn unresolved_workspace_does_not_trigger_closure_or_dispatch() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("closure-dispatch")?;
    let store = StateStore::new(&dir.path, RunMode::Live);
    let policy = trusted_policy()?;
    let wakeup_policy = agent_supervisor_planning::wakeup::WakeupPolicy::default();
    let scope = BlockedScope::from_repositories([RepositoryId::parse("acme-corp/service")?]);

    let issue_11 = open_issue("I_11", "acme-corp/service#11", "Active work in w1")?;
    let issue_22 = open_issue("I_22", "acme-corp/service#22", "Bound work in w2")?;
    let issue_99 = open_issue("I_99", "acme-corp/service#99", "Unstarted issue")?;
    let adapter = StubGithubAdapter {
        tickets: vec![issue_11, issue_22.clone(), issue_99],
    };

    let (healthy_snapshot, healthy_worktrees) = build_snapshot(AgentStatus::Blocked, false)?;
    let healthy_herdr = StubHerdr {
        snapshot: healthy_snapshot,
        worktrees: healthy_worktrees,
    };
    let dispatcher = CountingDispatcher::new();
    let baseline_report = execute_run_pass(
        &store,
        Timestamp::parse("2026-12-20T10:00:00Z")?,
        &healthy_herdr,
        &[&adapter],
        &HealthyCodexbar,
        &dispatcher,
        pass_options(&policy, &wakeup_policy, &scope),
    )?;
    assert_eq!(baseline_report.partial_errors.len(), 0);

    let (blocked_id, finished_id) = seed_active_w2_work(&store, &issue_22)?;

    let (degraded_snapshot, degraded_worktrees) = build_snapshot(AgentStatus::Done, true)?;
    let degraded_herdr = StubHerdr {
        snapshot: degraded_snapshot,
        worktrees: degraded_worktrees,
    };
    let degraded_dispatcher = CountingDispatcher::new();
    let report = execute_run_pass(
        &store,
        Timestamp::parse("2026-12-20T10:05:00Z")?,
        &degraded_herdr,
        &[&adapter],
        &HealthyCodexbar,
        &degraded_dispatcher,
        pass_options(&policy, &wakeup_policy, &scope),
    )?;

    assert_eq!(report.partial_errors.len(), 1);
    assert_eq!(
        report.partial_errors.first().map(PartialError::scope),
        Some(&PartialErrorScope::HerdrWorkspace {
            workspace_id: HerdrId::parse("w2")?,
        })
    );
    assert_eq!(degraded_dispatcher.dispatches.get(), 0);
    assert!(report.sent_decisions.is_empty());
    assert!(!report.obsoleted_decisions.contains(&blocked_id));
    assert!(!report.obsoleted_decisions.contains(&finished_id));

    let plan = report.plan.as_ref().ok_or("plan")?;
    assert!(
        plan.items
            .iter()
            .all(|item| item.reason != Reason::Selected)
    );
    assert!(plan.items.iter().any(|item| {
        item.candidate.work_id == "acme-corp/service#99" && item.reason == Reason::Degraded
    }));

    let persisted = store.load_state()?.ok_or("persisted state")?;
    assert!(
        persisted
            .planning()
            .executions
            .contains_key("acme-corp/service#22")
    );
    assert_eq!(
        persisted
            .find_decision(&blocked_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    assert_eq!(
        persisted
            .find_decision(&finished_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    Ok(())
}

struct StubCleanupForge {
    pr: CleanupPullRequest,
}

impl CleanupForgePort for StubCleanupForge {
    fn view_pull_request(
        &self,
        _repository: &RepositoryId,
        _number: u64,
    ) -> Result<CleanupPullRequest, String> {
        Ok(self.pr.clone())
    }

    fn list_pull_requests_for_branch(
        &self,
        _repository: &RepositoryId,
        _branch: &str,
    ) -> Result<Vec<CleanupPullRequestSummary>, String> {
        Ok(vec![CleanupPullRequestSummary {
            number: PullRequestNumber::new(41).map_err(|err| err.to_string())?,
            pull_request: self.pr.clone(),
        }])
    }
}

struct StubCleanupHerdr {
    workspaces: Vec<WorkspaceSummary>,
    removed: Cell<usize>,
}

impl HerdrWorkspacePort for StubCleanupHerdr {
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String> {
        Ok(self.workspaces.clone())
    }

    fn remove_worktree(&self, _workspace_id: &str) -> Result<(), String> {
        self.removed.set(self.removed.get() + 1);
        Ok(())
    }

    fn close_workspace(&self, _workspace_id: &str) -> Result<(), String> {
        Ok(())
    }
}

struct StubCleanupGit {
    root: PathBuf,
    checkout: PathBuf,
    head: CommitSha,
    deleted_local: Cell<usize>,
    deleted_remote: Cell<usize>,
}

impl GitRepositoryPort for StubCleanupGit {
    fn origin_url(&self, _root: &Path) -> Result<String, String> {
        Ok("https://github.com/acme-corp/service.git".to_owned())
    }

    fn worktrees(&self, _root: &Path) -> Result<Vec<GitWorktree>, String> {
        Ok(vec![
            GitWorktree {
                path: self.root.clone(),
                branch: Some("main".to_owned()),
                locked: false,
            },
            GitWorktree {
                path: self.checkout.clone(),
                branch: Some("issue-41-feature".to_owned()),
                locked: false,
            },
        ])
    }

    fn fetch_origin_main(&self, _root: &Path) -> Result<(), String> {
        Ok(())
    }

    fn origin_main_commit(&self, _root: &Path) -> Result<String, String> {
        Ok(self.head.as_str().to_owned())
    }

    fn is_ancestor(&self, _root: &Path, _commit: &str, _target: &str) -> Result<bool, String> {
        Ok(true)
    }

    fn branch_tip(&self, _root: &Path, _branch: &str) -> Result<Option<String>, String> {
        Ok(Some(self.head.as_str().to_owned()))
    }

    fn git_common_dir(&self, _path: &Path) -> Result<String, String> {
        Ok(self.root.join(".git").display().to_string())
    }

    fn is_worktree_clean(&self, _path: &Path) -> Result<bool, String> {
        Ok(true)
    }

    fn head_commit(&self, _path: &Path) -> Result<String, String> {
        Ok(self.head.as_str().to_owned())
    }

    fn is_contained_in_remote_tracking(&self, _path: &Path, _commit: &str) -> Result<bool, String> {
        Ok(true)
    }

    fn delete_local_branch(&self, _root: &Path, _branch: &str) -> Result<(), String> {
        self.deleted_local.set(self.deleted_local.get() + 1);
        Ok(())
    }

    fn remote_branch_ls(&self, _root: &Path, _branch: &str) -> Result<String, String> {
        Ok(format!("{}\trefs/heads/issue-41-feature", self.head))
    }

    fn delete_remote_branch(
        &self,
        _root: &Path,
        _remote: &str,
        _branch: &str,
        _expected_head: &str,
    ) -> Result<(), String> {
        self.deleted_remote.set(self.deleted_remote.get() + 1);
        Ok(())
    }
}

#[test]
fn unresolved_and_unknown_workspaces_never_trigger_cleanup() -> Result<(), Box<dyn Error>> {
    assert_cleanup_skips_workspace("unresolved_in_snapshot", AgentStatus::Done, true)?;
    assert_cleanup_skips_workspace("unknown_agent_status", AgentStatus::Unknown, false)?;
    Ok(())
}

fn cleanup_fixture_state(
    repo_root: &Path,
    checkout: &Path,
    head: &CommitSha,
    merge: &CommitSha,
) -> Result<MachineState, Box<dyn Error>> {
    let mut state = MachineState::empty(RunMode::Live, Timestamp::parse("2026-12-20T10:00:00Z")?);
    state
        .cleanups_mut()
        .push(agent_supervisor_store::cleanup::CleanupRecord {
            repository: RepositoryId::parse("acme-corp/service")?,
            number: PullRequestNumber::new(41)?,
            target: Some(agent_supervisor_store::cleanup::Target {
                root: repo_root.to_path_buf(),
                remote: "https://github.com/acme-corp/service.git".to_owned(),
                checkout: checkout.to_path_buf(),
                workspace: "w2".to_owned(),
                branch: "issue-41-feature".to_owned(),
                head: head.clone(),
                merge: merge.clone(),
            }),
            complete: false,
            events: Vec::new(),
        });
    Ok(state)
}

fn assert_cleanup_skips_workspace(
    label: &str,
    status: AgentStatus,
    unresolved: bool,
) -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new(label)?;
    let repo_root = dir.path.join("repo");
    let checkout = dir.path.join("checkout");
    fs::create_dir(&repo_root)?;
    fs::create_dir(&checkout)?;
    let repo_root = repo_root.canonicalize()?;
    let checkout = checkout.canonicalize()?;

    let store = StateStore::new(dir.path.join("state"), RunMode::Live);
    let head = CommitSha::parse("0123456789abcdef0123456789abcdef01234567")?;
    let merge = CommitSha::parse("fedcba9876543210fedcba9876543210fedcba98")?;
    let mut state = cleanup_fixture_state(&repo_root, &checkout, &head, &merge)?;

    let forge = StubCleanupForge {
        pr: CleanupPullRequest {
            state: "MERGED".to_owned(),
            base_ref_name: "main".to_owned(),
            head_ref_name: "issue-41-feature".to_owned(),
            head_ref_oid: head.clone(),
            is_cross_repository: false,
            merge_commit: Some(MergeCommit { oid: merge }),
        },
    };
    let w2_id = HerdrId::parse("w2")?;
    let herdr = StubCleanupHerdr {
        workspaces: vec![WorkspaceSummary {
            id: w2_id.clone(),
            agent_status: status,
            worktree: Some(WorkspaceWorktree {
                checkout_path: checkout.clone(),
                is_linked_worktree: true,
            }),
        }],
        removed: Cell::new(0),
    };
    let git = StubCleanupGit {
        root: repo_root,
        checkout,
        head,
        deleted_local: Cell::new(0),
        deleted_remote: Cell::new(0),
    };
    let config = CleanupConfig {
        repositories: vec!["acme-corp/service".to_owned()],
        timeout: Duration::from_secs(5),
        ..CleanupConfig::default()
    };
    let unresolved_ids = if unresolved { vec![w2_id] } else { Vec::new() };

    let lock = match store.try_acquire_run_lock()? {
        agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) => lock,
        agent_supervisor_store::store::RunLockAcquisition::Busy => {
            return Err("lock unexpectedly busy".into());
        }
    };
    run_with_ports_and_unresolved(
        &lock,
        &mut state,
        &config,
        &forge,
        &herdr,
        &git,
        &unresolved_ids,
    )?;
    let mut discovery_state =
        MachineState::empty(RunMode::Live, Timestamp::parse("2026-12-20T10:05:00Z")?);
    run_with_ports_and_unresolved(
        &lock,
        &mut discovery_state,
        &config,
        &forge,
        &herdr,
        &git,
        &unresolved_ids,
    )?;
    lock.release()?;

    assert_eq!(herdr.removed.get(), 0, "{label}: worktree removed");
    assert_eq!(git.deleted_local.get(), 0, "{label}: local branch deleted");
    assert_eq!(
        git.deleted_remote.get(),
        0,
        "{label}: remote branch deleted"
    );
    let record = state.cleanups().first().ok_or("cleanup record")?;
    assert!(!record.complete, "{label}: cleanup must not complete");
    assert!(
        record
            .events
            .iter()
            .any(|event| event.outcome == "skipped:workspace_unknown"),
        "{label}: expected skipped:workspace_unknown, got {:?}",
        record.events
    );
    assert!(
        discovery_state.cleanups().is_empty(),
        "{label}: untracked discovery must skip unknown workspace"
    );
    Ok(())
}
