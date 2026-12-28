#[path = "cleanup/completion_confirm.rs"]
mod completion_confirm;
#[path = "cleanup/review_merge.rs"]
mod review_merge;
#[path = "cleanup/stale_decisions.rs"]
mod stale_decisions;

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    error::Error,
    fs,
    num::{NonZeroU32, NonZeroU64},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CommitSha,
    ConsumptionUnit, EventId, ExternalId, Forge, HerdrId, NonEmptyText, PullRequest,
    PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION,
    SchedulingMetadata, Ticket, TicketInput, TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_forge::cleanup::{
    CleanupAuthor, CleanupForgePort, CleanupIssue, CleanupPullRequest, CleanupPullRequestSummary,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, Priority, Readiness, Reason, RepositoryPolicy, RepositoryRule,
    StepTrigger,
};
use agent_supervisor_process::{
    git::{GitRepositoryPort, GitWorktree},
    herdr::{
        AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrSnapshot, HerdrSnapshotInput,
        HerdrWorkspacePort, SnapshotCounters, WorkspaceSummary, WorkspaceWorktree,
    },
};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    control,
    inspection::read_snapshot_at,
    plan::{PlanPolicy, PlanSnapshot, plan},
    run::{AdapterSource, RunError},
};
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    planning::{CompletionConfirmation, Execution},
    store::{
        DecisionId, DecisionKind, DecisionRecord, HumanDecisionContext, MachineState, RunLock,
        RunLockAcquisition, RunMode, StateStore,
    },
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const REPO: &str = "example/service";
const BRANCH: &str = "issue-1-feature";
const ACTOR: &str = "work-bot";
const NOW: &str = "2026-01-02T03:04:05Z";

struct Git {
    root: PathBuf,
    tree: PathBuf,
    forge: Forge,
    clean: bool,
    pushed: bool,
    head: CommitSha,
    linked: bool,
}

impl GitRepositoryPort for Git {
    fn origin_url(&self, _: &Path) -> Result<String, String> {
        let host = if self.forge == Forge::Github {
            "github.com"
        } else {
            "bitbucket.org"
        };
        Ok(format!("https://{host}/{REPO}.git"))
    }

    fn worktrees(&self, _: &Path) -> Result<Vec<GitWorktree>, String> {
        let primary = GitWorktree {
            path: self.root.clone(),
            branch: Some("main".to_owned()),
            locked: false,
        };
        let checkout = GitWorktree {
            path: self.tree.clone(),
            branch: Some(BRANCH.to_owned()),
            locked: false,
        };
        Ok(if self.linked {
            vec![primary, checkout]
        } else {
            vec![checkout]
        })
    }

    fn head(&self, _: &Path) -> Result<CommitSha, String> {
        Ok(self.head.clone())
    }

    fn remote_contains(&self, _: &Path, _: &CommitSha) -> Result<bool, String> {
        Ok(self.pushed)
    }

    fn is_worktree_clean(&self, _: &Path) -> Result<bool, String> {
        Ok(self.clean)
    }
}

struct Herdr {
    workspaces: RefCell<Vec<WorkspaceSummary>>,
    closed: RefCell<Vec<HerdrId>>,
    fail: Cell<bool>,
}

impl Herdr {
    fn new(workspace: HerdrId, terminal: HerdrId, tree: PathBuf) -> TestResult<Self> {
        Ok(Self {
            workspaces: RefCell::new(vec![WorkspaceSummary {
                id: workspace,
                label: None,
                pane_id: Some(HerdrId::parse("w1:p1")?),
                agent_name: None,
                terminal_id: Some(terminal),
                agent_status: AgentStatus::Done,
                completion_seq: Some(1),
                worktree: Some(WorkspaceWorktree {
                    checkout_path: tree,
                    is_linked_worktree: true,
                }),
                tab_count: 1,
                pane_count: 1,
            }]),
            closed: RefCell::default(),
            fail: Cell::new(false),
        })
    }
}

impl HerdrWorkspacePort for Herdr {
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String> {
        Ok(self.workspaces.borrow().clone())
    }

    fn close_workspace(&self, workspace: &HerdrId) -> Result<(), String> {
        if self.fail.get() {
            return Err("workspace_close_failed".to_owned());
        }
        self.closed.borrow_mut().push(workspace.clone());
        self.workspaces
            .borrow_mut()
            .retain(|candidate| &candidate.id != workspace);
        Ok(())
    }
}

struct Github(Vec<CleanupPullRequestSummary>);

impl CleanupForgePort for Github {
    fn authenticated_actor(&self) -> Result<ActorId, String> {
        ActorId::parse(ACTOR).map_err(|error| error.to_string())
    }

    fn view_issue(
        &self,
        _: &RepositoryId,
        number: PullRequestNumber,
    ) -> Result<CleanupIssue, String> {
        let actor = || {
            ActorId::parse(ACTOR)
                .map(|login| CleanupAuthor { login })
                .map_err(|error| error.to_string())
        };
        Ok(CleanupIssue {
            id: ExternalId::parse("issue-node").map_err(|error| error.to_string())?,
            number,
            state: "CLOSED".to_owned(),
            state_reason: "COMPLETED".to_owned(),
            author: actor()?,
            assignees: vec![actor()?],
            labels: Vec::new(),
        })
    }

    fn list_pull_requests_for_branch(
        &self,
        _: &RepositoryId,
        _: &str,
    ) -> Result<Vec<CleanupPullRequestSummary>, String> {
        Ok(self.0.clone())
    }
}

struct Linear(Ticket);

impl AdapterSource for Linear {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Linear
    }

    fn cleanup_ticket(&self, work: &str) -> Result<Option<Ticket>, RunError> {
        Ok((self.0.key().as_str() == work).then(|| self.0.clone()))
    }

    fn collect(
        &self,
        _: Option<&ApiConsumption>,
        at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        adapter(AdapterId::Linear, at, Vec::new(), Vec::new()).map_err(RunError::Validation)
    }
}

struct Bitbucket;

impl AdapterSource for Bitbucket {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Bitbucket
    }

    fn cleanup_actor(&self) -> Result<Option<ActorId>, RunError> {
        ActorId::parse("forge-bot")
            .map(Some)
            .map_err(RunError::Validation)
    }

    fn collect(
        &self,
        _: Option<&ApiConsumption>,
        at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        adapter(AdapterId::Bitbucket, at, Vec::new(), Vec::new()).map_err(RunError::Validation)
    }
}

fn adapter(
    id: AdapterId,
    at: Timestamp,
    pull_requests: Vec<PullRequest>,
    tickets: Vec<Ticket>,
) -> Result<AdapterResult, agent_supervisor_domain::ValidationError> {
    AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: id,
        collected_at: at,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
        pull_requests,
        tickets,
        partial_errors: Vec::new(),
    })
}

struct Fixture {
    dir: PathBuf,
    store: StateStore,
    state: MachineState,
    herdr: Herdr,
    git: Git,
    github: Github,
    work: String,
    policy: PlanPolicy,
    adapters: Vec<AdapterResult>,
}

impl Fixture {
    fn new(mode: RunMode, forge: Forge, work: &str) -> TestResult<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "session-close-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let root = dir.join("primary");
        let tree = dir.join("checkout");
        fs::create_dir_all(&root)?;
        fs::create_dir(&tree)?;
        let workspace = HerdrId::parse("w1")?;
        let terminal = HerdrId::parse("terminal-1")?;
        let repo = RepositoryId::parse(REPO)?;
        let time = Timestamp::parse(NOW)?;
        let mut state = MachineState::empty(mode, time.clone());
        state.planning_mut().executions.insert(
            work.to_owned(),
            Execution {
                profile: None,
                decision_id: "agent-launch".to_owned(),
                workflow: "default".to_owned(),
                step: "implement".to_owned(),
                terminal_id: terminal.to_string(),
                before_seq: 0,
                before_completion: None,
                submitted: true,
                verified: true,
                expects_pr: true,
                completion: Some(CompletionConfirmation {
                    observed_at: time.clone(),
                    completion_seq: 1,
                    confirmed: true,
                }),
            },
        );
        state.planning_mut().session_cleanups.insert(
            terminal.to_string(),
            SessionCleanup::new(
                work.to_owned(),
                Some(WorkspaceLaunch {
                    workspace: workspace.clone(),
                    root_pane: HerdrId::parse("w1:p1")?,
                    checkout: tree.clone(),
                    legacy_agent_name: None,
                    repository: repo.clone(),
                    forge,
                    branch: BRANCH.to_owned(),
                }),
            ),
        );
        let policy = PlanPolicy {
            repositories: BTreeMap::from([(
                repo.clone(),
                RepositoryRule {
                    policy: RepositoryPolicy::Assigned,
                    user: Some(ACTOR.to_owned()),
                    active_cap: None,
                },
            )]),
            repository_forges: BTreeMap::from([(repo.clone(), forge)]),
            linear_targets: BTreeMap::from([(work.to_owned(), vec![repo])]),
            ..PlanPolicy::default()
        };
        let git = Git {
            root,
            tree: tree.clone(),
            forge,
            clean: true,
            pushed: true,
            head: CommitSha::parse("a".repeat(40))?,
            linked: true,
        };
        let herdr = Herdr::new(workspace, terminal, tree)?;
        let source = if forge == Forge::Github {
            AdapterId::Github
        } else {
            AdapterId::Bitbucket
        };
        Ok(Self {
            store: StateStore::new(dir.join("state"), mode),
            state,
            dir,
            herdr,
            git,
            github: Github(Vec::new()),
            work: work.to_owned(),
            policy,
            adapters: vec![adapter(source, time, Vec::new(), Vec::new())?],
        })
    }

    fn github_pr(&mut self, state: &str, draft: bool, author: &str) -> TestResult {
        self.github.0 = vec![CleanupPullRequestSummary {
            number: PullRequestNumber::new(1)?,
            pull_request: CleanupPullRequest {
                state: state.to_owned(),
                is_draft: draft,
                author: CleanupAuthor {
                    login: ActorId::parse(author)?,
                },
                head_ref_name: BRANCH.to_owned(),
                head_ref_oid: self.git.head.clone(),
                is_cross_repository: false,
            },
        }];
        Ok(())
    }

    fn linear_ticket(&self, state: &str) -> TestResult<Ticket> {
        Ok(Ticket::new(TicketInput {
            scheduling: SchedulingMetadata {
                assignees: vec![ACTOR.to_owned()],
                complete: true,
                ..SchedulingMetadata::default()
            },
            tracker: Tracker::Linear,
            id: ExternalId::parse("issue-node")?,
            key: TicketKey::parse(&self.work)?,
            title: NonEmptyText::parse("Example ticket")?,
            state: TicketState::parse(state)?,
            updated_at: Timestamp::parse(NOW)?,
            coordinator: None,
            has_open_pull_request: false,
            comments: Vec::new(),
        })?)
    }

    fn make_legacy(&mut self, agent_name: &str, label: &str) -> TestResult {
        self.state.planning_mut().session_cleanups.clear();
        let workspace = self
            .herdr
            .workspaces
            .get_mut()
            .first_mut()
            .ok_or("workspace")?;
        workspace.agent_name = Some(agent_name.to_owned());
        workspace.label = Some(label.to_owned());
        Ok(())
    }

    fn snapshot(status: AgentStatus, unresolved: bool) -> TestResult<HerdrSnapshot> {
        Self::snapshot_with_seq(status, unresolved, Some(1))
    }

    fn snapshot_with_seq(
        status: AgentStatus,
        unresolved: bool,
        completion_seq: Option<u64>,
    ) -> TestResult<HerdrSnapshot> {
        let agent = AgentSnapshot::new(AgentSnapshotInput {
            terminal_id: HerdrId::parse("terminal-1")?,
            workspace_id: HerdrId::parse("w1")?,
            tab_id: HerdrId::parse("w1:t1")?,
            pane_id: HerdrId::parse("w1:p1")?,
            status,
            agent: Some(NonEmptyText::parse("codex")?),
            focused: false,
            revision: 1,
            state_change_seq: 1,
            completion_seq,
            repository: None,
            issue_key: None,
        });
        let snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
            schema_version: SCHEMA_VERSION,
            herdr_version: NonEmptyText::parse("test")?,
            protocol: NonZeroU32::MIN,
            counters: SnapshotCounters {
                workspaces: 1,
                tabs: 1,
                panes: 1,
                agents: 1,
                idle: u64::from(status == AgentStatus::Idle),
                working: u64::from(status == AgentStatus::Working),
                blocked: u64::from(status == AgentStatus::Blocked),
                done: u64::from(status == AgentStatus::Done),
                unknown: u64::from(status == AgentStatus::Unknown),
            },
            agents: vec![agent],
            active_issue_sessions: Vec::new(),
        })?;
        Ok(if unresolved {
            snapshot.with_unresolved_workspaces(vec![HerdrId::parse("w1")?], Vec::new())
        } else {
            snapshot
        })
    }

    fn lock(&self) -> TestResult<RunLock> {
        match self.store.try_acquire_run_lock()? {
            RunLockAcquisition::Acquired(lock) => Ok(lock),
            RunLockAcquisition::Busy => Err("unexpected busy run lock".into()),
        }
    }

    fn pass(
        &mut self,
        status: AgentStatus,
        unresolved: bool,
        sources: &[&dyn AdapterSource],
    ) -> TestResult {
        self.pass_with_seq(status, unresolved, Some(1), sources)
    }

    fn pass_with_seq(
        &mut self,
        status: AgentStatus,
        unresolved: bool,
        completion_seq: Option<u64>,
        sources: &[&dyn AdapterSource],
    ) -> TestResult {
        let lock = self.lock()?;
        let snapshot = Self::snapshot_with_seq(status, unresolved, completion_seq)?;
        run_with_ports(
            &lock,
            &mut self.state,
            &CleanupInputs {
                policy: &self.policy,
                snapshot: &snapshot,
                adapters: &self.adapters,
                sources,
            },
            &CleanupPorts {
                github: &self.github,
                git: &self.git,
                herdr: &self.herdr,
            },
        )?;
        lock.release()?;
        Ok(())
    }

    fn pass_done(&mut self) -> TestResult {
        self.pass(AgentStatus::Done, false, &[])
    }

    fn outcomes(&self) -> TestResult<Vec<String>> {
        let status = read_snapshot_at(&self.store, Some(NOW))?.status;
        let events = status
            .get("cleanup_events")
            .and_then(serde_json::Value::as_array)
            .ok_or("cleanup events")?;
        events
            .iter()
            .map(|event| {
                event
                    .get("outcome")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| "missing outcome".into())
            })
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn ready_and_merged_prs_close_once_and_leave_checkout() -> TestResult {
    for (pr_state, pushed, outcome) in [
        ("OPEN", true, "closed:pull_request_ready"),
        ("MERGED", false, "closed:pull_request_merged"),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr(pr_state, false, ACTOR)?;
        fixture.git.pushed = pushed;
        fixture.pass_done()?;
        fixture.state = fixture.store.load_state()?.ok_or("lost state")?;
        fixture.pass_done()?;
        assert_eq!(
            fixture.herdr.closed.borrow().as_slice(),
            [HerdrId::parse("w1")?]
        );
        assert!(fixture.git.tree.is_dir());
        assert_eq!(fixture.outcomes()?, [outcome]);
    }
    Ok(())
}

#[test]
fn completed_linear_ticket_closes_even_if_no_longer_polled() -> TestResult {
    for legacy in [false, true] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
        if legacy {
            fixture.make_legacy(LEGACY_NAME, "DEMO-1")?;
        }
        fixture.adapters.push(adapter(
            AdapterId::Linear,
            Timestamp::parse(NOW)?,
            Vec::new(),
            Vec::new(),
        )?);
        let source = Linear(fixture.linear_ticket("done")?);
        fixture.pass(AgentStatus::Done, false, &[&source])?;
        assert_eq!(fixture.outcomes()?, ["closed:ticket_completed"]);
    }
    Ok(())
}

#[test]
fn completed_github_issue_is_read_outside_open_issue_snapshot() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "example/service#1")?;
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["closed:ticket_completed"]);
    Ok(())
}

#[test]
fn ready_bitbucket_pr_closes_idle_linear_workspace() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let time = Timestamp::parse(NOW)?;
    fixture.adapters = vec![
        adapter(
            AdapterId::Bitbucket,
            time.clone(),
            vec![PullRequest::new(PullRequestInput {
                forge: Forge::Bitbucket,
                repository: RepositoryId::parse(REPO)?,
                number: PullRequestNumber::new(2)?,
                title: NonEmptyText::parse("Example PR")?,
                source_branch: Some(NonEmptyText::parse(BRANCH)?),
                destination_branch: None,
                state: PullRequestState::Open,
                is_draft: false,
                head_sha: fixture.git.head.clone(),
                author: ActorId::parse("forge-bot")?,
                updated_at: time.clone(),
                ci_runs: Vec::new(),
                reviews: Vec::new(),
                requested_reviewers: None,
                review_viewer: None,
                comments: Vec::new(),
                threads: Vec::new(),
                tasks: Vec::new(),
            })?],
            Vec::new(),
        )?,
        adapter(
            AdapterId::Linear,
            time.clone(),
            Vec::new(),
            vec![fixture.linear_ticket("in_progress")?],
        )?,
    ];
    fixture.pass(AgentStatus::Idle, false, &[&Bitbucket])?;
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
    let mut state = fixture.store.load_state()?.ok_or("lost state")?;
    state.planning_mut().executions.clear();
    let candidate = Candidate {
        id: "another-start".to_owned(),
        work_id: fixture.work.clone(),
        repository: Some(RepositoryId::parse(REPO)?),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::LinearIssue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: time.clone(),
        author: Some(ACTOR.to_owned()),
        assignees: vec![ACTOR.to_owned()],
        labels: Vec::new(),
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    };
    let snapshot = PlanSnapshot {
        candidates: vec![candidate],
        workload: Vec::new(),
        quota_used_percent: Some(10.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
    };
    let result = plan(&snapshot, &fixture.policy, state.planning(), &time)?;
    assert!(matches!(result.items.as_slice(), [item] if item.reason == Reason::Handled));
    assert_eq!(result.capacity.active.used, 0);
    Ok(())
}

#[test]
fn restarted_terminal_keeps_supervisor_workspace_ownership() -> TestResult {
    for same_pane in [true, false] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr("OPEN", false, ACTOR)?;
        let planning = fixture.state.planning_mut();
        let execution = planning
            .executions
            .get_mut(&fixture.work)
            .ok_or("execution")?;
        execution.completion = Some(agent_supervisor_store::planning::CompletionConfirmation {
            observed_at: Timestamp::parse(NOW)?,
            completion_seq: 1,
            confirmed: true,
        });
        let mut prior = planning
            .session_cleanups
            .remove("terminal-1")
            .ok_or("launch")?;
        if !same_pane {
            prior.launch.as_mut().ok_or("ownership")?.root_pane = HerdrId::parse("w1:p2")?;
        }
        planning
            .session_cleanups
            .insert("previous-terminal".to_owned(), prior);
        let mut current = SessionCleanup::new(fixture.work.clone(), None);
        current.legacy_recovery_blocked = true;
        planning
            .session_cleanups
            .insert("terminal-1".to_owned(), current);
        fixture.pass_done()?;
        fixture.state = fixture.store.load_state()?.ok_or("state")?;
        fixture.pass_done()?;
        if same_pane {
            assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
            assert_eq!(
                fixture.herdr.closed.borrow().as_slice(),
                [HerdrId::parse("w1")?]
            );
            assert!(fixture.git.tree.is_dir());
        } else {
            assert_eq!(
                fixture.outcomes()?,
                ["skipped:workspace_ownership_unverified"]
            );
            assert!(fixture.herdr.closed.borrow().is_empty());
        }
    }
    Ok(())
}

#[test]
fn unsafe_workspaces_are_kept_with_one_event_per_reason() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    for (status, reason) in [
        (AgentStatus::Working, "agent_working"),
        (AgentStatus::Blocked, "agent_blocked"),
        (AgentStatus::Unknown, "agent_unknown"),
    ] {
        fixture.pass(status, false, &[])?;
        assert!(fixture.outcomes()?.contains(&format!("skipped:{reason}")));
    }
    fixture.pass(AgentStatus::Done, true, &[])?;
    fixture.git.clean = false;
    fixture.pass_done()?;
    fixture.pass_done()?;
    fixture.git.clean = true;
    fixture.git.pushed = false;
    fixture.pass_done()?;
    fixture.git.pushed = true;
    fixture.git.linked = false;
    fixture.pass_done()?;
    fixture.git.linked = true;
    fixture.github_pr("OPEN", true, ACTOR)?;
    fixture.pass_done()?;
    fixture.github_pr("OPEN", false, "another-user")?;
    fixture.pass_done()?;
    assert_eq!(
        fixture.outcomes()?,
        [
            "skipped:agent_working",
            "skipped:agent_blocked",
            "skipped:agent_unknown",
            "skipped:workspace_unknown",
            "skipped:dirty_worktree",
            "skipped:unpushed_commits",
            "skipped:not_linked_worktree",
            "skipped:work_not_published_or_completed",
            "skipped:pull_request_owned_by_someone_else",
        ]
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn manual_workspaces_and_old_execution_without_workspace_provenance_are_kept() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    fixture.state.planning_mut().session_cleanups.clear();
    let execution = fixture
        .state
        .planning_mut()
        .executions
        .remove(&fixture.work)
        .ok_or("execution")?;
    fixture.pass_done()?;
    assert!(fixture.outcomes()?.is_empty());
    fixture
        .state
        .planning_mut()
        .executions
        .insert(fixture.work.clone(), execution);
    let lock = fixture.lock()?;
    lock.save_state(&fixture.state)?;
    lock.release()?;
    fixture.state = fixture.store.load_state()?.ok_or("old state")?;
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["skipped:legacy_agent_name_mismatch"]);
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

const LEGACY_NAME: &str = "work-bot-11fab5852416ab7d60efcf";
const LEGACY_LABEL: &str = "service#1";

#[test]
fn matching_legacy_agent_and_label_close_with_persisted_binding() -> TestResult {
    for label in [LEGACY_LABEL, "#1"] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr("OPEN", false, ACTOR)?;
        fixture.make_legacy(LEGACY_NAME, label)?;
        fixture.pass_done()?;
        assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
        let state = fixture.store.load_state()?.ok_or("state")?;
        let record = state
            .planning()
            .session_cleanups
            .get("terminal-1")
            .ok_or("record")?;
        assert!(record.closed && record.launch.is_some());
    }
    Ok(())
}

#[test]
fn legacy_name_label_and_terminal_claim_must_match() -> TestResult {
    for (name, label, duplicate, expected) in [
        (
            "renamed-bot",
            LEGACY_LABEL,
            false,
            "legacy_agent_name_mismatch",
        ),
        (
            LEGACY_NAME,
            "another-work-item",
            false,
            "legacy_workspace_label_mismatch",
        ),
        (LEGACY_NAME, "#2", false, "legacy_workspace_label_mismatch"),
        (
            LEGACY_NAME,
            "other#1",
            false,
            "legacy_workspace_label_mismatch",
        ),
        (
            LEGACY_NAME,
            LEGACY_LABEL,
            true,
            "legacy_terminal_claim_ambiguous",
        ),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr("OPEN", false, ACTOR)?;
        fixture.make_legacy(name, label)?;
        if duplicate {
            let mut other = fixture
                .state
                .planning()
                .executions
                .get(&fixture.work)
                .ok_or("execution")?
                .clone();
            other.verified = false;
            other.completion = None;
            fixture
                .state
                .planning_mut()
                .executions
                .insert("other-work".to_owned(), other);
        }
        fixture.pass_done()?;
        fixture.pass_done()?;
        assert_eq!(fixture.outcomes()?, [format!("skipped:{expected}")]);
        assert!(fixture.herdr.closed.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn working_legacy_agent_keeps_workspace_even_with_a_published_pr() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    fixture.make_legacy(LEGACY_NAME, LEGACY_LABEL)?;
    fixture
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .agent_status = AgentStatus::Working;
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["skipped:agent_working"]);
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn known_reuse_cannot_turn_into_legacy_ownership() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    fixture.make_legacy(LEGACY_NAME, LEGACY_LABEL)?;
    let mut record = SessionCleanup::new(fixture.work.clone(), None);
    record.legacy_recovery_blocked = true;
    fixture
        .state
        .planning_mut()
        .session_cleanups
        .insert("terminal-1".to_owned(), record);
    fixture.pass_done()?;
    assert_eq!(
        fixture.outcomes()?,
        ["skipped:workspace_ownership_unverified"]
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn renaming_a_previously_recovered_agent_keeps_workspace() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.make_legacy(LEGACY_NAME, LEGACY_LABEL)?;
    fixture.pass_done()?;
    fixture.state = fixture.store.load_state()?.ok_or("state")?;
    assert!(
        fixture
            .state
            .planning()
            .session_cleanups
            .get("terminal-1")
            .is_some_and(|record| record.launch.is_some())
    );
    fixture
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .agent_name = Some("renamed".to_owned());
    fixture.github_pr("OPEN", false, ACTOR)?;
    fixture.pass_done()?;
    assert_eq!(
        fixture.outcomes()?,
        [
            "skipped:work_not_published_or_completed",
            "skipped:legacy_agent_name_mismatch"
        ]
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn pending_human_question_keeps_workspace_and_full_question() -> TestResult {
    check_pending_human_question(false)?;
    check_pending_human_question(true)
}

fn check_pending_human_question(legacy: bool) -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    if legacy {
        fixture.make_legacy(LEGACY_NAME, LEGACY_LABEL)?;
    }
    let id = DecisionId::parse("operator-question")?;
    let time = Timestamp::parse(NOW)?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse("agent_question")?,
            vec![EventId::PullRequestHead {
                pr: agent_supervisor_domain::PullRequestKey::new(
                    Forge::Github,
                    RepositoryId::parse(REPO)?,
                    PullRequestNumber::new(1)?,
                ),
                head_sha: fixture.git.head.clone(),
            }],
            NonEmptyText::parse("Question needs an answer")?,
            time.clone(),
        )?)?;
    let question = NonEmptyText::parse("Which of the two supported settings should this use?")?;
    fixture.state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(&fixture.work)?,
            question: Some(question.clone()),
        },
    )?;
    fixture
        .state
        .await_decision_human(&id, time, NonEmptyText::parse("Waiting for response")?)?;
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["skipped:pending_human_decision"]);
    let state = fixture.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .find_decision(&id)
            .and_then(DecisionRecord::human_context)
            .and_then(|context| context.question.as_ref()),
        Some(&question)
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

fn fixture_with_launch_question() -> TestResult<(Fixture, DecisionId, Timestamp, NonEmptyText)> {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    let execution = fixture
        .state
        .planning()
        .executions
        .get(&fixture.work)
        .ok_or("execution")?;
    let id = DecisionId::parse(&execution.decision_id)?;
    let at = Timestamp::parse(NOW)?;
    let question = NonEmptyText::parse("Which setting should this use?")?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse("agent_launch")?,
            vec![EventId::PullRequestHead {
                pr: agent_supervisor_domain::PullRequestKey::new(
                    Forge::Github,
                    RepositoryId::parse(REPO)?,
                    PullRequestNumber::new(1)?,
                ),
                head_sha: fixture.git.head.clone(),
            }],
            NonEmptyText::parse("Launch agent")?,
            at.clone(),
        )?)?;
    fixture.state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(&fixture.work)?,
            question: Some(question.clone()),
        },
    )?;
    Ok((fixture, id, at, question))
}

#[test]
fn terminal_launch_questions_allow_workspace_close() -> TestResult {
    for obsolete in [false, true] {
        let (mut fixture, id, at, question) = fixture_with_launch_question()?;
        if obsolete {
            fixture
                .state
                .mark_decision_obsolete(&id, at, NonEmptyText::parse("Superseded")?)?;
        } else {
            fixture.state.mark_direct_decision_completed(
                &id,
                at,
                NonEmptyText::parse("Step completed")?,
            )?;
        }
        assert_eq!(
            fixture
                .state
                .historical_decision(&id)
                .and_then(DecisionRecord::human_context)
                .and_then(|context| context.question.as_ref()),
            Some(&question)
        );
        fixture.pass_done()?;
        assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
        assert_eq!(*fixture.herdr.closed.borrow(), [HerdrId::parse("w1")?]);
    }
    Ok(())
}

#[test]
fn active_launch_questions_keep_workspace_open() -> TestResult {
    use agent_supervisor_store::store::DecisionStatus::{AwaitingHuman, Claimed, Pending, Sent};

    for status in [Pending, Sent, Claimed, AwaitingHuman] {
        let (mut fixture, id, at, _) = fixture_with_launch_question()?;
        if matches!(status, Sent | Claimed) {
            fixture.state.mark_decision_sent(&id, at.clone())?;
        }
        if status == Claimed {
            fixture
                .state
                .mark_decision_claimed(&id, NonZeroU64::MIN, at.clone())?;
        }
        if status == AwaitingHuman {
            fixture.state.await_decision_human(
                &id,
                at,
                NonEmptyText::parse("Waiting for response")?,
            )?;
        }
        assert_eq!(
            fixture
                .state
                .active_decision(&id)
                .map(DecisionRecord::status),
            Some(status)
        );
        fixture.pass_done()?;
        assert_eq!(fixture.outcomes()?, ["skipped:pending_human_decision"]);
        assert!(fixture.herdr.closed.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn dry_run_pause_and_failed_close_keep_the_workspace() -> TestResult {
    let mut dry = Fixture::new(
        RunMode::DryRun,
        Forge::Github,
        "pr:github:example/service#1",
    )?;
    dry.github_pr("OPEN", false, ACTOR)?;
    dry.pass_done()?;
    assert!(dry.herdr.closed.borrow().is_empty());
    let mut live = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    live.github_pr("OPEN", false, ACTOR)?;
    control::set_paused(live.store.paths(), true)?;
    live.pass_done()?;
    assert!(live.herdr.closed.borrow().is_empty());
    control::set_paused(live.store.paths(), false)?;
    live.herdr.fail.set(true);
    live.pass_done()?;
    assert!(live.herdr.closed.borrow().is_empty());
    assert!(
        live.outcomes()?
            .iter()
            .any(|outcome| outcome == "skipped:workspace_close_failed")
    );
    live.herdr.fail.set(false);
    live.pass_done()?;
    live.pass_done()?;
    assert_eq!(live.herdr.closed.borrow().len(), 1);
    Ok(())
}

#[test]
fn dispatch_errors_still_run_workspace_cleanup() -> TestResult {
    use agent_supervisor_planning::wakeup::WakeupPolicy;
    use agent_supervisor_process::{
        herdr::HerdrError,
        route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
    };
    use agent_supervisor_runtime::{
        cleanup::CleanupConfig,
        plan::Plan,
        run::{
            BlockedConfig, HerdrSource, RunPassOptions, WakeupBatch, WakeupDispatcher,
            WakeupOutcome, execute_run_pass,
        },
    };
    use agent_supervisor_store::session_events::SessionEventConfig;
    use std::time::Duration;

    struct Snapshot(HerdrSnapshot);

    impl HerdrSource for Snapshot {
        fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
            Ok(self.0.clone())
        }
    }

    struct NoQuota;

    impl CodexbarRunner for NoQuota {
        fn run_usage(&self, _: Provider) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("quota unavailable".to_owned()))
        }

        fn run_guard(&self, _: Provider, _: GuardWindow) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("quota unavailable".to_owned()))
        }
    }

    struct FailingDispatcher(bool);

    impl WakeupDispatcher for FailingDispatcher {
        fn dispatch(&self, _: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
            Ok(WakeupOutcome::Skipped)
        }

        fn recover(
            &self,
            _: &RunLock,
            _: &mut MachineState,
            _: &Timestamp,
        ) -> Result<(), RunError> {
            if self.0 {
                return Err(RunError::WakeupDispatch {
                    message: "Recovery failed".to_owned(),
                });
            }
            Ok(())
        }

        fn record_human_steps(
            &self,
            _: &RunLock,
            _: &mut MachineState,
            _: &Plan,
            _: &[DecisionRecord],
            _: &PlanPolicy,
            _: &Timestamp,
        ) -> Result<(), RunError> {
            Err(RunError::WakeupDispatch {
                message: "Dispatch failed".to_owned(),
            })
        }
    }

    for (fail_recovery, message) in [(true, "Recovery failed"), (false, "Dispatch failed")] {
        let fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        let lock = fixture.lock()?;
        lock.save_state(&fixture.state)?;
        lock.release()?;
        let inputs = Snapshot(Fixture::snapshot(AgentStatus::Blocked, false)?);
        let result = execute_run_pass(
            &fixture.store,
            Timestamp::parse(NOW)?,
            &inputs,
            &[&Bitbucket],
            &NoQuota,
            &FailingDispatcher(fail_recovery),
            RunPassOptions {
                planning: &fixture.policy,
                cleanup: Some(&CleanupConfig {
                    timeout: Duration::from_secs(1),
                }),
                incidents: None,
                self_update: None,
                worktree_overlaps: None,
                loop_detection: None,
                outcome_metrics: None,
                policy: &WakeupPolicy::default(),
                blocked_config: BlockedConfig::default(),
                blocked_scope: None,
                budget_policy: None,
                session_events: SessionEventConfig::default(),
            },
        );
        assert!(
            matches!(&result, Err(RunError::WakeupDispatch { message: error }) if error == message),
            "{result:?}"
        );
        assert_eq!(fixture.outcomes()?, ["skipped:agent_blocked"]);
    }
    Ok(())
}

#[test]
fn interrupted_close_recovers_from_persisted_request_without_replaying() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let record = fixture
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session")?;
    record.request = Some(CloseRequest {
        reason: "pull_request_ready".to_owned(),
        merged_pull_request: None,
    });
    let lock = fixture.lock()?;
    lock.save_state(&fixture.state)?;
    lock.release()?;
    fixture.state = fixture.store.load_state()?.ok_or("lost state")?;
    fixture.state.planning_mut().executions.clear();
    fixture.herdr.workspaces.borrow_mut().clear();
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert!(
        fixture
            .state
            .planning()
            .ticket_start_already_closed(&fixture.work)
    );
    Ok(())
}
