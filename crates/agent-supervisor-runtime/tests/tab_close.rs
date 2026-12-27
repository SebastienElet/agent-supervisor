use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, CommitSha,
    ConsumptionUnit, ExternalId, Forge, HerdrId, NonEmptyText, PullRequest, PullRequestInput,
    PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, SchedulingMetadata, Ticket,
    TicketInput, TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_forge::tab_close::{TabCloseForgePort, TabClosePullRequest, TabCloseTicket};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::{
    git::{GitRepositoryPort, GitWorktree},
    herdr::{
        AgentSnapshot, AgentSnapshotInput, HerdrError, HerdrSnapshot, HerdrSnapshotInput,
        HerdrWorkspacePort, SnapshotCounters, WorkspaceSummary, WorkspaceWorktree,
    },
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::{
    cleanup::{
        CleanupConfig,
        tab_close::{TabClosePorts, close_finished_tabs_with_ports},
    },
    control,
    plan::PlanPolicy,
    run::{
        AdapterSource, BlockedConfig, DisabledWakeupDispatcher, HerdrSource, RunError,
        RunPassOptions, execute_run_pass,
    },
};
use agent_supervisor_store::{
    planning::Execution,
    session_events::SessionEventConfig,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, HumanDecisionContext,
        MachineState, RunLockAcquisition, RunMode, StateStore,
    },
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);
const NOW: &str = "2026-12-15T14:00:00Z";
const LATER: &str = "2026-12-15T14:15:00Z";
const HEAD_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> TestResult<Self> {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-tab-close-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path.canonicalize()?))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct FakeHerdr {
    workspaces: RefCell<Vec<WorkspaceSummary>>,
    closed: RefCell<Vec<String>>,
    removed: RefCell<Vec<String>>,
}

impl FakeHerdr {
    fn with_workspace(
        workspace_id: &str,
        status: AgentStatus,
        checkout_path: PathBuf,
        is_linked_worktree: bool,
    ) -> TestResult<Self> {
        Ok(Self {
            workspaces: RefCell::new(vec![WorkspaceSummary {
                id: HerdrId::parse(workspace_id)?,
                agent_status: status,
                worktree: Some(WorkspaceWorktree {
                    checkout_path,
                    is_linked_worktree,
                }),
            }]),
            closed: RefCell::new(Vec::new()),
            removed: RefCell::new(Vec::new()),
        })
    }
}

impl HerdrWorkspacePort for FakeHerdr {
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String> {
        Ok(self.workspaces.borrow().clone())
    }

    fn remove_worktree(&self, workspace_id: &str) -> Result<(), String> {
        self.removed.borrow_mut().push(workspace_id.to_owned());
        Ok(())
    }

    fn close_workspace(&self, workspace_id: &str) -> Result<(), String> {
        self.closed.borrow_mut().push(workspace_id.to_owned());
        self.workspaces
            .borrow_mut()
            .retain(|ws| ws.id.as_str() != workspace_id);
        Ok(())
    }
}

struct FakeGit {
    root: PathBuf,
    checkout: PathBuf,
    origin: String,
    branch: Option<String>,
    clean: RefCell<bool>,
    head: RefCell<String>,
    in_remote_tracking: RefCell<bool>,
    deleted_local: RefCell<Vec<String>>,
    deleted_remote: RefCell<Vec<String>>,
}

impl FakeGit {
    fn new(root: PathBuf, checkout: PathBuf, origin: &str, branch: &str) -> Self {
        Self {
            root,
            checkout,
            origin: origin.to_owned(),
            branch: Some(branch.to_owned()),
            clean: RefCell::new(true),
            head: RefCell::new(HEAD_SHA.to_owned()),
            in_remote_tracking: RefCell::new(true),
            deleted_local: RefCell::new(Vec::new()),
            deleted_remote: RefCell::new(Vec::new()),
        }
    }
}

impl GitRepositoryPort for FakeGit {
    fn origin_url(&self, _root: &Path) -> Result<String, String> {
        Ok(self.origin.clone())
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
                branch: self.branch.clone(),
                locked: false,
            },
        ])
    }

    fn fetch_origin_main(&self, _root: &Path) -> Result<(), String> {
        Ok(())
    }

    fn origin_main_commit(&self, _root: &Path) -> Result<String, String> {
        Ok(HEAD_SHA.to_owned())
    }

    fn is_ancestor(&self, _root: &Path, _commit: &str, _target: &str) -> Result<bool, String> {
        Ok(true)
    }

    fn branch_tip(&self, _root: &Path, _branch: &str) -> Result<Option<String>, String> {
        Ok(Some(self.head.borrow().clone()))
    }

    fn git_common_dir(&self, _path: &Path) -> Result<String, String> {
        Ok(self.root.join(".git").display().to_string())
    }

    fn is_worktree_clean(&self, _path: &Path) -> Result<bool, String> {
        Ok(*self.clean.borrow())
    }

    fn head_commit(&self, _path: &Path) -> Result<String, String> {
        Ok(self.head.borrow().clone())
    }

    fn is_contained_in_remote_tracking(&self, _path: &Path, _commit: &str) -> Result<bool, String> {
        Ok(*self.in_remote_tracking.borrow())
    }

    fn delete_local_branch(&self, _root: &Path, branch: &str) -> Result<(), String> {
        self.deleted_local.borrow_mut().push(branch.to_owned());
        Ok(())
    }

    fn remote_branch_ls(&self, _root: &Path, _branch: &str) -> Result<String, String> {
        Ok(String::new())
    }

    fn delete_remote_branch(
        &self,
        _root: &Path,
        _remote: &str,
        branch: &str,
        _expected_head: &str,
    ) -> Result<(), String> {
        self.deleted_remote.borrow_mut().push(branch.to_owned());
        Ok(())
    }
}

#[derive(Default)]
struct FakeForge {
    branch_prs: RefCell<Vec<TabClosePullRequest>>,
    viewed_pr: RefCell<Option<TabClosePullRequest>>,
    ticket: RefCell<Option<TabCloseTicket>>,
}

impl TabCloseForgePort for FakeForge {
    fn list_pull_requests_for_branch(
        &self,
        _forge: Forge,
        _repository: &RepositoryId,
        _branch: &str,
    ) -> Result<Vec<TabClosePullRequest>, String> {
        Ok(self.branch_prs.borrow().clone())
    }

    fn view_pull_request(
        &self,
        _forge: Forge,
        _repository: &RepositoryId,
        _number: u64,
    ) -> Result<TabClosePullRequest, String> {
        self.viewed_pr
            .borrow()
            .clone()
            .ok_or_else(|| "not_found".to_owned())
    }

    fn view_ticket(
        &self,
        _tracker: Tracker,
        _repository: Option<&RepositoryId>,
        _work_id: &str,
    ) -> Result<TabCloseTicket, String> {
        self.ticket
            .borrow()
            .clone()
            .ok_or_else(|| "not_found".to_owned())
    }
}

fn agent(
    terminal_id: &str,
    workspace_id: &str,
    status: AgentStatus,
    repo: Option<&str>,
    issue_key: Option<&str>,
) -> TestResult<AgentSnapshot> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:t1"))?,
        pane_id: HerdrId::parse(format!("{workspace_id}:p1"))?,
        agent: Some(NonEmptyText::parse("codex")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq: 2,
        completion_seq: Some(1),
        issue_key: issue_key.map(TicketKey::parse).transpose()?,
        repository: repo.map(RepositoryId::parse).transpose()?,
    }))
}

fn herdr_snapshot(agents: Vec<AgentSnapshot>) -> TestResult<HerdrSnapshot> {
    let mut idle = 0;
    let mut working = 0;
    let mut blocked = 0;
    let mut done = 0;
    let mut unknown = 0;
    for item in &agents {
        match item.status() {
            AgentStatus::Idle => idle += 1,
            AgentStatus::Working => working += 1,
            AgentStatus::Blocked => blocked += 1,
            AgentStatus::Done => done += 1,
            AgentStatus::Unknown => unknown += 1,
        }
    }
    let count = u64::try_from(agents.len())?;
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: NonZeroU32::new(22).ok_or("protocol")?,
        counters: SnapshotCounters {
            workspaces: count.max(1),
            tabs: count.max(1),
            panes: count.max(1),
            agents: count,
            idle,
            working,
            blocked,
            done,
            unknown,
        },
        agents,
        active_issue_sessions: Vec::new(),
    })?)
}

fn bitbucket_policy_and_config() -> TestResult<(PlanPolicy, CleanupConfig)> {
    let repo = RepositoryId::parse("acme-corp/web")?;
    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        repo.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("linear-user".to_owned()),
            active_cap: None,
        },
    );
    policy
        .repository_forges
        .insert(repo.clone(), Forge::Bitbucket);
    policy
        .linear_targets
        .insert("ENG-42".to_owned(), vec![repo.clone()]);
    let mut repo_owners = BTreeMap::new();
    repo_owners.insert(
        repo,
        vec!["linear-user".to_owned(), "{bot-uuid}".to_owned()],
    );
    let config = CleanupConfig {
        linear_assignee_id: Some("linear-user".to_owned()),
        repo_owners,
        ..CleanupConfig::default()
    };
    Ok((policy, config))
}

fn linear_ticket(key: &str, state: &str, assignee: &str, labels: &[&str]) -> TestResult<Ticket> {
    Ok(Ticket::new(TicketInput {
        scheduling: SchedulingMetadata {
            assignees: vec![assignee.to_owned()],
            labels: labels.iter().map(|s| (*s).to_owned()).collect(),
            complete: true,
            ..SchedulingMetadata::default()
        },
        tracker: Tracker::Linear,
        id: ExternalId::parse("lin-42")?,
        key: TicketKey::parse(key)?,
        title: NonEmptyText::parse("Ticket title")?,
        state: TicketState::parse(state)?,
        updated_at: Timestamp::parse(NOW)?,
        coordinator: None,
        has_open_pull_request: false,
        comments: Vec::new(),
    })?)
}

fn bitbucket_pr(
    number: u64,
    branch: &str,
    state: PullRequestState,
    is_draft: bool,
    author: &str,
) -> TestResult<PullRequest> {
    Ok(PullRequest::new(PullRequestInput {
        forge: Forge::Bitbucket,
        repository: RepositoryId::parse("acme-corp/web")?,
        number: PullRequestNumber::new(number)?,
        title: NonEmptyText::parse("ENG-42 feature")?,
        source_branch: Some(NonEmptyText::parse(branch)?),
        state,
        is_draft,
        head_sha: CommitSha::parse(HEAD_SHA)?,
        author: ActorId::parse(author)?,
        updated_at: Timestamp::parse(NOW)?,
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        requested_reviewers: None,
        review_viewer: Some(ActorId::parse("{bot-uuid}")?),
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?)
}

fn adapter_result(
    adapter: AdapterId,
    prs: Vec<PullRequest>,
    tickets: Vec<Ticket>,
) -> TestResult<AdapterResult> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter,
        collected_at: Timestamp::parse(NOW)?,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            1,
            Some(99),
            Some(100),
            None,
        )?,
        pull_requests: prs,
        tickets,
        partial_errors: Vec::new(),
    })?)
}

fn execution(decision_id: &str, terminal_id: &str) -> Execution {
    Execution {
        profile: None,
        decision_id: decision_id.to_owned(),
        workflow: "ticket".to_owned(),
        step: "start".to_owned(),
        terminal_id: terminal_id.to_owned(),
        before_seq: 1,
        before_completion: None,
        submitted: true,
        verified: true,
        expects_pr: true,
        completion: None,
    }
}

fn seed_origin_decision(
    state: &mut MachineState,
    decision_id: &str,
    ticket: &Ticket,
    handled: bool,
) -> TestResult<DecisionId> {
    let id = DecisionId::parse(decision_id)?;
    let now = Timestamp::parse(NOW)?;
    let record = DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![ticket.event_id()],
        NonEmptyText::parse("Start ENG-42")?,
        now.clone(),
    )?;
    state.insert_pending_decision(record)?;
    state.mark_decision_sent_via(&id, now.clone(), DeliveryChannel::Direct)?;
    if handled {
        state.mark_direct_decision_completed(&id, now, NonEmptyText::parse("Completed")?)?;
    }
    Ok(id)
}

#[test]
fn closes_finished_session_on_open_ready_bitbucket_pr_without_removing_worktree() -> TestResult {
    let dir = TempDir::new("open-pr")?;
    let root = dir.path().join("repo");
    let checkout = dir.path().join("wt-eng-42");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(&checkout)?;
    let store = StateStore::new(dir.path().join("state"), RunMode::Live);
    let (policy, config) = bitbucket_policy_and_config()?;
    let ticket = linear_ticket("ENG-42", "in_progress", "linear-user", &[])?;
    let pr = bitbucket_pr(
        12,
        "ENG-42-workflow",
        PullRequestState::Open,
        false,
        "{bot-uuid}",
    )?;

    let mut state = MachineState::empty(RunMode::Live, Timestamp::parse(NOW)?);
    state.upsert_adapter(adapter_result(
        AdapterId::Linear,
        Vec::new(),
        vec![ticket.clone()],
    )?);
    state.upsert_adapter(adapter_result(AdapterId::Bitbucket, vec![pr], Vec::new())?);
    seed_origin_decision(&mut state, "dec-open-pr", &ticket, false)?;
    state
        .planning_mut()
        .executions
        .insert("ENG-42".to_owned(), execution("dec-open-pr", "term_1"));

    let snapshot = herdr_snapshot(vec![agent(
        "term_1",
        "w2",
        AgentStatus::Done,
        Some("acme-corp/web"),
        Some("ENG-42"),
    )?])?;
    let herdr = FakeHerdr::with_workspace("w2", AgentStatus::Done, checkout.clone(), true)?;
    let git = FakeGit::new(
        root,
        checkout.clone(),
        "git@bitbucket.org:acme-corp/web.git",
        "ENG-42-workflow",
    );
    let forge = FakeForge::default();

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    close_finished_tabs_with_ports(
        &lock,
        &mut state,
        &snapshot,
        &policy,
        &config,
        &[],
        TabClosePorts {
            herdr: &herdr,
            git: &git,
            forge: &forge,
        },
    )?;
    lock.release()?;

    assert_eq!(*herdr.closed.borrow(), vec!["w2"]);
    assert!(herdr.removed.borrow().is_empty());
    assert!(git.deleted_local.borrow().is_empty());
    assert!(git.deleted_remote.borrow().is_empty());
    assert!(checkout.exists());
    assert!(state.has_closed_tab_for_work("ENG-42"));
    assert!(!state.planning().executions.contains_key("ENG-42"));
    let record = state.tab_closes().first().ok_or("tab close record")?;
    assert!(record.closed);
    assert_eq!(record.events.len(), 1);
    assert_eq!(
        record.events.first().map(|e| e.outcome.as_str()),
        Some("workspace_closed:open_pr")
    );
    Ok(())
}

#[test]
fn closes_finished_session_on_merged_pr_when_head_matches_merged_pr_head() -> TestResult {
    let dir = TempDir::new("merged-pr")?;
    let root = dir.path().join("repo");
    let checkout = dir.path().join("wt-eng-42");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(&checkout)?;
    let store = StateStore::new(dir.path().join("state"), RunMode::Live);
    let (policy, config) = bitbucket_policy_and_config()?;
    let ticket = linear_ticket("ENG-42", "in_progress", "linear-user", &[])?;

    let mut state = MachineState::empty(RunMode::Live, Timestamp::parse(NOW)?);
    state.upsert_adapter(adapter_result(
        AdapterId::Linear,
        Vec::new(),
        vec![ticket.clone()],
    )?);
    state.upsert_adapter(adapter_result(
        AdapterId::Bitbucket,
        Vec::new(),
        Vec::new(),
    )?);
    seed_origin_decision(&mut state, "dec-merged", &ticket, true)?;
    state
        .planning_mut()
        .executions
        .insert("ENG-42".to_owned(), execution("dec-merged", "term_1"));

    let snapshot = herdr_snapshot(vec![agent(
        "term_1",
        "w2",
        AgentStatus::Done,
        Some("acme-corp/web"),
        Some("ENG-42"),
    )?])?;
    let herdr = FakeHerdr::with_workspace("w2", AgentStatus::Done, checkout.clone(), true)?;
    let git = FakeGit::new(
        root,
        checkout,
        "git@bitbucket.org:acme-corp/web.git",
        "ENG-42-workflow",
    );
    *git.in_remote_tracking.borrow_mut() = false;
    let forge = FakeForge::default();
    forge.branch_prs.borrow_mut().push(TabClosePullRequest {
        number: PullRequestNumber::new(12)?,
        state: PullRequestState::Merged,
        is_draft: false,
        head_ref_name: "ENG-42-workflow".to_owned(),
        head_ref_oid: CommitSha::parse(HEAD_SHA)?,
        author: Some("{bot-uuid}".to_owned()),
    });

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    close_finished_tabs_with_ports(
        &lock,
        &mut state,
        &snapshot,
        &policy,
        &config,
        &[],
        TabClosePorts {
            herdr: &herdr,
            git: &git,
            forge: &forge,
        },
    )?;
    lock.release()?;

    assert_eq!(*herdr.closed.borrow(), vec!["w2"]);
    assert!(herdr.removed.borrow().is_empty());
    assert!(git.deleted_local.borrow().is_empty());
    assert!(git.deleted_remote.borrow().is_empty());
    assert_eq!(
        state
            .tab_closes()
            .first()
            .and_then(|r| r.events.first())
            .map(|e| e.outcome.as_str()),
        Some("workspace_closed:merged_pr")
    );
    Ok(())
}

#[test]
fn closes_finished_session_on_completed_ticket_in_review_and_done() -> TestResult {
    for (case, in_snapshot_state, live_state) in [
        ("in_review", Some("in_review"), None),
        ("done_via_live_lookup", None, Some("done")),
    ] {
        let dir = TempDir::new(case)?;
        let root = dir.path().join("repo");
        let checkout = dir.path().join("wt-eng-42");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&checkout)?;
        let store = StateStore::new(dir.path().join("state"), RunMode::Live);
        let (policy, config) = bitbucket_policy_and_config()?;
        let seed_ticket = linear_ticket("ENG-42", "in_progress", "linear-user", &[])?;

        let mut state = MachineState::empty(RunMode::Live, Timestamp::parse(NOW)?);
        let tickets = match in_snapshot_state {
            Some(st) => vec![linear_ticket("ENG-42", st, "linear-user", &[])?],
            None => Vec::new(),
        };
        state.upsert_adapter(adapter_result(AdapterId::Linear, Vec::new(), tickets)?);
        state.upsert_adapter(adapter_result(
            AdapterId::Bitbucket,
            Vec::new(),
            Vec::new(),
        )?);
        seed_origin_decision(&mut state, "dec-done-ticket", &seed_ticket, true)?;
        state
            .planning_mut()
            .executions
            .insert("ENG-42".to_owned(), execution("dec-done-ticket", "term_1"));

        let snapshot = herdr_snapshot(vec![agent(
            "term_1",
            "w2",
            AgentStatus::Done,
            Some("acme-corp/web"),
            Some("ENG-42"),
        )?])?;
        let herdr = FakeHerdr::with_workspace("w2", AgentStatus::Done, checkout.clone(), true)?;
        let git = FakeGit::new(
            root,
            checkout,
            "git@bitbucket.org:acme-corp/web.git",
            "ENG-42-workflow",
        );
        let forge = FakeForge::default();
        if let Some(st) = live_state {
            *forge.ticket.borrow_mut() = Some(TabCloseTicket {
                state: TicketState::parse(st)?,
                assignees: vec!["linear-user".to_owned()],
                author: Some("linear-user".to_owned()),
                labels: Vec::new(),
            });
        }

        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("lock busy".into());
        };
        close_finished_tabs_with_ports(
            &lock,
            &mut state,
            &snapshot,
            &policy,
            &config,
            &[],
            TabClosePorts {
                herdr: &herdr,
                git: &git,
                forge: &forge,
            },
        )?;
        lock.release()?;

        assert_eq!(*herdr.closed.borrow(), vec!["w2"], "case={case}");
        assert!(herdr.removed.borrow().is_empty());
        assert_eq!(
            state
                .tab_closes()
                .first()
                .and_then(|r| r.events.first())
                .map(|e| e.outcome.as_str()),
            Some("workspace_closed:completed_ticket"),
            "case={case}"
        );
    }
    Ok(())
}

fn run_close(
    store: &StateStore,
    state: &mut MachineState,
    snapshot: &HerdrSnapshot,
    policy: &PlanPolicy,
    config: &CleanupConfig,
    ports: TabClosePorts<'_>,
) -> TestResult {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    close_finished_tabs_with_ports(&lock, state, snapshot, policy, config, &[], ports)?;
    lock.release()?;
    Ok(())
}

fn run_followup_pass(
    store: &StateStore,
    policy: &PlanPolicy,
    linear: AdapterResult,
    bitbucket: AdapterResult,
) -> TestResult<agent_supervisor_runtime::run::RunReport> {
    let fixtures = PassFixtures {
        herdr: herdr_snapshot(Vec::new())?,
    };
    let linear_adapter = StaticAdapter {
        id: AdapterId::Linear,
        result: linear,
    };
    let bitbucket_adapter = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket,
    };
    Ok(execute_run_pass(
        store,
        Timestamp::parse(LATER)?,
        &fixtures,
        &[&linear_adapter, &bitbucket_adapter],
        &FakeCodexbar,
        &DisabledWakeupDispatcher,
        RunPassOptions {
            planning: policy,
            cleanup: None,
            incidents: None,
            self_update: None,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            policy: &policy.wakeup,
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
            session_events: SessionEventConfig::default(),
        },
    )?)
}

fn setup_guard_inputs(case: &str) -> TestResult<(PlanPolicy, CleanupConfig, Ticket, PullRequest)> {
    let (mut policy, mut config) = bitbucket_policy_and_config()?;
    let assignee = if case == "other_ticket_assignee" {
        "other-user"
    } else {
        "linear-user"
    };
    let labels: &[&str] = if case == "excluded_label" {
        &["manual"]
    } else {
        &[]
    };
    if case == "excluded_ticket" {
        config.exclude_tickets.push("ENG-42".to_owned());
    }
    if case == "excluded_label" {
        config.exclude_labels.push("manual".to_owned());
    }
    if case == "observe_repo" {
        let repo = RepositoryId::parse("acme-corp/web")?;
        if let Some(rule) = policy.repositories.get_mut(&repo) {
            rule.policy = RepositoryPolicy::Observe;
        }
    }
    let ticket = linear_ticket("ENG-42", "in_progress", assignee, labels)?;
    let pr_author = if case == "other_pr_author" {
        "{someone-else}"
    } else {
        "{bot-uuid}"
    };
    let pr = bitbucket_pr(
        12,
        "ENG-42-workflow",
        PullRequestState::Open,
        case == "draft_pr",
        pr_author,
    )?;
    Ok((policy, config, ticket, pr))
}

#[test]
fn guards_keep_working_dirty_unpushed_non_worktree_manual_other_owner_and_excluded() -> TestResult {
    for case in [
        "working",
        "blocked",
        "unknown",
        "dirty",
        "unpushed",
        "not_worktree",
        "primary_checkout",
        "manual",
        "other_pr_author",
        "other_ticket_assignee",
        "excluded_ticket",
        "excluded_label",
        "ignored_work",
        "observe_repo",
        "draft_pr",
    ] {
        assert_guard_case(case)?;
    }
    Ok(())
}

fn assert_guard_case(case: &str) -> TestResult {
    let dir = TempDir::new(case)?;
    let root = dir.path().join("repo");
    let checkout = dir.path().join("wt-eng-42");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(&checkout)?;
    let store = StateStore::new(dir.path().join("state"), RunMode::Live);
    let (policy, config, ticket, pr) = setup_guard_inputs(case)?;
    let mut state = MachineState::empty(RunMode::Live, Timestamp::parse(NOW)?);
    state.upsert_adapter(adapter_result(
        AdapterId::Linear,
        Vec::new(),
        vec![ticket.clone()],
    )?);
    state.upsert_adapter(adapter_result(AdapterId::Bitbucket, vec![pr], Vec::new())?);
    if case == "ignored_work" {
        state
            .planning_mut()
            .ignored_work
            .insert("ENG-42".to_owned());
    }
    if case != "manual" {
        seed_origin_decision(&mut state, "dec-guard", &ticket, true)?;
        state
            .planning_mut()
            .executions
            .insert("ENG-42".to_owned(), execution("dec-guard", "term_1"));
    }
    let status = match case {
        "working" => AgentStatus::Working,
        "blocked" => AgentStatus::Blocked,
        "unknown" => AgentStatus::Unknown,
        _ => AgentStatus::Done,
    };
    let ws_path = if case == "primary_checkout" {
        root.clone()
    } else {
        checkout.clone()
    };
    let snapshot = herdr_snapshot(vec![agent(
        "term_1",
        "w2",
        status,
        Some("acme-corp/web"),
        Some("ENG-42"),
    )?])?;
    let herdr = FakeHerdr::with_workspace("w2", status, ws_path, case != "not_worktree")?;
    let git = FakeGit::new(
        root,
        checkout,
        "git@bitbucket.org:acme-corp/web.git",
        "ENG-42-workflow",
    );
    if case == "dirty" {
        *git.clean.borrow_mut() = false;
    }
    if case == "unpushed" {
        *git.in_remote_tracking.borrow_mut() = false;
        OTHER_SHA.clone_into(&mut git.head.borrow_mut());
    }
    let forge = FakeForge::default();
    let ports = TabClosePorts {
        herdr: &herdr,
        git: &git,
        forge: &forge,
    };
    run_close(&store, &mut state, &snapshot, &policy, &config, ports)?;
    run_close(&store, &mut state, &snapshot, &policy, &config, ports)?;

    assert!(herdr.closed.borrow().is_empty(), "case={case}");
    assert!(herdr.removed.borrow().is_empty(), "case={case}");
    if case == "manual" {
        assert!(state.tab_closes().is_empty(), "manual must not be tracked");
    } else {
        let record = state.tab_closes().first().ok_or("skip record")?;
        assert!(!record.closed, "case={case}");
        assert_eq!(
            record.events.len(),
            1,
            "no duplicate skip events for {case}"
        );
    }
    Ok(())
}

#[test]
fn pending_human_decision_blocks_unless_full_question_and_context_are_preserved() -> TestResult {
    for preserved in [false, true] {
        assert_human_decision_case(preserved)?;
    }
    Ok(())
}

fn seed_human_case_decision(
    state: &mut MachineState,
    ticket: &Ticket,
    preserved: bool,
) -> TestResult<DecisionId> {
    let (dec_id, kind, summary, question) = if preserved {
        (
            "agent-question-preserved",
            "agent_question",
            "Agent requested an operator decision",
            Some(NonEmptyText::parse(
                "Which rollout flag should be default?",
            )?),
        )
    } else {
        (
            "workflow-human-no-question",
            "workflow_human",
            "Workflow requires human intervention",
            None,
        )
    };
    let id = DecisionId::parse(dec_id)?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse(kind)?,
        vec![ticket.event_id()],
        NonEmptyText::parse(summary)?,
        Timestamp::parse(NOW)?,
    )?)?;
    state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("ENG-42")?,
            question,
        },
    )?;
    Ok(id)
}

fn assert_human_decision_case(preserved: bool) -> TestResult {
    let dir = TempDir::new(if preserved {
        "human-preserved"
    } else {
        "human-pane-bound"
    })?;
    let root = dir.path().join("repo");
    let checkout = dir.path().join("wt-eng-42");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(&checkout)?;
    let store = StateStore::new(dir.path().join("state"), RunMode::Live);
    let (policy, config) = bitbucket_policy_and_config()?;
    let ticket = linear_ticket("ENG-42", "in_progress", "linear-user", &[])?;
    let pr = bitbucket_pr(
        12,
        "ENG-42-workflow",
        PullRequestState::Open,
        false,
        "{bot-uuid}",
    )?;
    let mut state = MachineState::empty(RunMode::Live, Timestamp::parse(NOW)?);
    state.upsert_adapter(adapter_result(
        AdapterId::Linear,
        Vec::new(),
        vec![ticket.clone()],
    )?);
    state.upsert_adapter(adapter_result(AdapterId::Bitbucket, vec![pr], Vec::new())?);
    seed_origin_decision(&mut state, "dec-human-origin", &ticket, true)?;
    state
        .planning_mut()
        .executions
        .insert("ENG-42".to_owned(), execution("dec-human-origin", "term_1"));
    let id = seed_human_case_decision(&mut state, &ticket, preserved)?;

    let snapshot = herdr_snapshot(vec![agent(
        "term_1",
        "w2",
        AgentStatus::Done,
        Some("acme-corp/web"),
        Some("ENG-42"),
    )?])?;
    let herdr = FakeHerdr::with_workspace("w2", AgentStatus::Done, checkout.clone(), true)?;
    let git = FakeGit::new(
        root,
        checkout,
        "git@bitbucket.org:acme-corp/web.git",
        "ENG-42-workflow",
    );
    let forge = FakeForge::default();
    run_close(
        &store,
        &mut state,
        &snapshot,
        &policy,
        &config,
        TabClosePorts {
            herdr: &herdr,
            git: &git,
            forge: &forge,
        },
    )?;

    if preserved {
        assert_eq!(*herdr.closed.borrow(), vec!["w2"]);
        let active = state
            .active_decision(&id)
            .ok_or("preserved decision must remain active")?;
        assert_eq!(
            active
                .human_context()
                .and_then(|c| c.question.as_ref())
                .map(NonEmptyText::as_str),
            Some("Which rollout flag should be default?")
        );
    } else {
        assert!(herdr.closed.borrow().is_empty());
        assert_eq!(
            state
                .tab_closes()
                .first()
                .and_then(|r| r.events.first())
                .map(|e| e.outcome.as_str()),
            Some("skipped:pending_human_decision")
        );
    }
    Ok(())
}

#[test]
fn dry_run_and_pause_prevent_closing() -> TestResult {
    for mode_label in ["dry_run", "paused"] {
        let dir = TempDir::new(mode_label)?;
        let root = dir.path().join("repo");
        let checkout = dir.path().join("wt-eng-42");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&checkout)?;
        let mode = if mode_label == "dry_run" {
            RunMode::DryRun
        } else {
            RunMode::Live
        };
        let store = StateStore::new(dir.path().join("state"), mode);
        if mode_label == "paused" {
            control::set_paused(store.paths(), true)?;
        }
        let (policy, config) = bitbucket_policy_and_config()?;
        let ticket = linear_ticket("ENG-42", "in_review", "linear-user", &[])?;
        let mut state = MachineState::empty(mode, Timestamp::parse(NOW)?);
        state.upsert_adapter(adapter_result(
            AdapterId::Linear,
            Vec::new(),
            vec![ticket.clone()],
        )?);
        seed_origin_decision(&mut state, "dec-dry-pause", &ticket, true)?;
        state
            .planning_mut()
            .executions
            .insert("ENG-42".to_owned(), execution("dec-dry-pause", "term_1"));

        let snapshot = herdr_snapshot(vec![agent(
            "term_1",
            "w2",
            AgentStatus::Done,
            Some("acme-corp/web"),
            Some("ENG-42"),
        )?])?;
        let herdr = FakeHerdr::with_workspace("w2", AgentStatus::Done, checkout.clone(), true)?;
        let git = FakeGit::new(
            root,
            checkout,
            "git@bitbucket.org:acme-corp/web.git",
            "ENG-42-workflow",
        );
        let forge = FakeForge::default();

        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("lock busy".into());
        };
        close_finished_tabs_with_ports(
            &lock,
            &mut state,
            &snapshot,
            &policy,
            &config,
            &[],
            TabClosePorts {
                herdr: &herdr,
                git: &git,
                forge: &forge,
            },
        )?;
        lock.release()?;

        assert!(herdr.closed.borrow().is_empty(), "mode={mode_label}");
        assert!(state.tab_closes().is_empty(), "mode={mode_label}");
    }
    Ok(())
}

struct PassFixtures {
    herdr: HerdrSnapshot,
}

impl HerdrSource for PassFixtures {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.herdr.clone())
    }
}

struct StaticAdapter {
    id: AdapterId,
    result: AdapterResult,
}

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.id
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.result.clone())
    }
}

struct FakeCodexbar;

impl CodexbarRunner for FakeCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("offline".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json").to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("offline".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json").to_owned(),
            stderr: String::new(),
        })
    }
}

#[test]
fn closed_finished_session_does_not_relaunch_and_preserves_capacity_accounting() -> TestResult {
    let dir = TempDir::new("no-relaunch")?;
    let root = dir.path().join("repo");
    let checkout = dir.path().join("wt-eng-42");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(&checkout)?;
    let store = StateStore::new(dir.path().join("state"), RunMode::Live);
    let (policy, config) = bitbucket_policy_and_config()?;
    let ticket = linear_ticket("ENG-42", "in_progress", "linear-user", &[])?;

    let mut state = MachineState::empty(RunMode::Live, Timestamp::parse(NOW)?);
    state.upsert_adapter(adapter_result(
        AdapterId::Linear,
        Vec::new(),
        vec![ticket.clone()],
    )?);
    state.upsert_adapter(adapter_result(
        AdapterId::Bitbucket,
        Vec::new(),
        Vec::new(),
    )?);
    seed_origin_decision(&mut state, "dec-merged-loop", &ticket, true)?;
    state
        .planning_mut()
        .executions
        .insert("ENG-42".to_owned(), execution("dec-merged-loop", "term_1"));

    let snapshot_before = herdr_snapshot(vec![agent(
        "term_1",
        "w2",
        AgentStatus::Done,
        Some("acme-corp/web"),
        Some("ENG-42"),
    )?])?;
    let herdr = FakeHerdr::with_workspace("w2", AgentStatus::Done, checkout.clone(), true)?;
    let git = FakeGit::new(
        root,
        checkout,
        "git@bitbucket.org:acme-corp/web.git",
        "ENG-42-workflow",
    );
    let forge = FakeForge::default();
    forge.branch_prs.borrow_mut().push(TabClosePullRequest {
        number: PullRequestNumber::new(12)?,
        state: PullRequestState::Merged,
        is_draft: false,
        head_ref_name: "ENG-42-workflow".to_owned(),
        head_ref_oid: CommitSha::parse(HEAD_SHA)?,
        author: Some("{bot-uuid}".to_owned()),
    });

    run_close(
        &store,
        &mut state,
        &snapshot_before,
        &policy,
        &config,
        TabClosePorts {
            herdr: &herdr,
            git: &git,
            forge: &forge,
        },
    )?;
    assert_eq!(*herdr.closed.borrow(), vec!["w2"]);

    let report = run_followup_pass(
        &store,
        &policy,
        adapter_result(AdapterId::Linear, Vec::new(), vec![ticket])?,
        adapter_result(AdapterId::Bitbucket, Vec::new(), Vec::new())?,
    )?;

    assert!(
        report.created_decisions.is_empty(),
        "closed finished session must not enqueue a new start: {:?}",
        report.created_decisions
    );
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert_eq!(plan.capacity.open.used, 0);
    assert!(
        plan.items
            .iter()
            .all(|item| item.reason != agent_supervisor_planning::Reason::Selected),
        "closed finished session must not be selected for launch: {:?}",
        plan.items
    );
    Ok(())
}

fn legacy_pre_upgrade_state() -> TestResult<MachineState> {
    let legacy_json = serde_json::json!({
        "planning": {
            "executions": {
                "ENG-42": {
                    "decision_id": "dec-pre-upgrade",
                    "workflow": "ticket",
                    "step": "start",
                    "terminal_id": "term_legacy",
                    "before_seq": 1,
                    "before_completion": null,
                    "submitted": true,
                    "verified": true,
                    "expects_pr": true
                }
            }
        },
        "cleanups": [],
        "schema_version": 1,
        "mode": "live",
        "updated_at": NOW,
        "adapter_memory": {},
        "decisions": [],
        "history": []
    });
    Ok(serde_json::from_value(legacy_json)?)
}

#[test]
fn handles_existing_pre_upgrade_sessions_and_preserved_questions_survive_next_pass() -> TestResult {
    let dir = TempDir::new("pre-upgrade")?;
    let root = dir.path().join("repo");
    let checkout = dir.path().join("wt-eng-42");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(&checkout)?;
    let store = StateStore::new(dir.path().join("state"), RunMode::Live);
    let (policy, config) = bitbucket_policy_and_config()?;
    let ticket = linear_ticket("ENG-42", "in_progress", "linear-user", &[])?;
    let pr = bitbucket_pr(
        12,
        "ENG-42-workflow",
        PullRequestState::Open,
        false,
        "{bot-uuid}",
    )?;

    let mut state = legacy_pre_upgrade_state()?;
    assert!(state.tab_closes().is_empty());
    state.upsert_adapter(adapter_result(
        AdapterId::Linear,
        Vec::new(),
        vec![ticket.clone()],
    )?);
    state.upsert_adapter(adapter_result(
        AdapterId::Bitbucket,
        vec![pr.clone()],
        Vec::new(),
    )?);
    seed_origin_decision(&mut state, "dec-pre-upgrade", &ticket, true)?;

    let q_id = DecisionId::parse("agent-question-legacy")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        q_id.clone(),
        DecisionKind::parse("agent_question")?,
        vec![ticket.event_id()],
        NonEmptyText::parse("Agent requested an operator decision")?,
        Timestamp::parse(NOW)?,
    )?)?;
    state.set_decision_human_context(
        &q_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("ENG-42")?,
            question: Some(NonEmptyText::parse("Keep legacy migration flag?")?),
        },
    )?;

    let snapshot = herdr_snapshot(vec![agent(
        "term_legacy",
        "w2",
        AgentStatus::Done,
        Some("acme-corp/web"),
        Some("ENG-42"),
    )?])?;
    let herdr = FakeHerdr::with_workspace("w2", AgentStatus::Done, checkout.clone(), true)?;
    let git = FakeGit::new(
        root,
        checkout,
        "git@bitbucket.org:acme-corp/web.git",
        "ENG-42-workflow",
    );
    let forge = FakeForge::default();
    run_close(
        &store,
        &mut state,
        &snapshot,
        &policy,
        &config,
        TabClosePorts {
            herdr: &herdr,
            git: &git,
            forge: &forge,
        },
    )?;
    assert_eq!(*herdr.closed.borrow(), vec!["w2"]);

    let _report = run_followup_pass(
        &store,
        &policy,
        adapter_result(AdapterId::Linear, Vec::new(), vec![ticket])?,
        adapter_result(AdapterId::Bitbucket, vec![pr], Vec::new())?,
    )?;
    let reloaded = store.load_state()?.ok_or("reloaded state")?;
    let active_q = reloaded
        .active_decision(&q_id)
        .ok_or("preserved agent_question must stay active on next pass")?;
    assert_eq!(
        active_q
            .human_context()
            .and_then(|c| c.question.as_ref())
            .map(NonEmptyText::as_str),
        Some("Keep legacy migration flag?")
    );
    assert_eq!(
        active_q.human_context().map(|c| c.work_id.as_str()),
        Some("ENG-42")
    );
    Ok(())
}

#[test]
fn pane_dependent_decisions_unsurfaced_questions_and_multi_agent_workspaces_stay_open() -> TestResult
{
    for case in [
        "declared_blocked",
        "finished_without_pr",
        "unsurfaced_origin",
        "multi_agent",
    ] {
        assert_pane_dependent_case(case)?;
    }
    Ok(())
}

fn assert_pane_dependent_case(case: &str) -> TestResult {
    let dir = TempDir::new(case)?;
    let root = dir.path().join("repo");
    let checkout = dir.path().join("wt-eng-42");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(&checkout)?;
    let store = StateStore::new(dir.path().join("state"), RunMode::Live);
    let (policy, config) = bitbucket_policy_and_config()?;
    let ticket = linear_ticket("ENG-42", "in_progress", "linear-user", &[])?;
    let pr = bitbucket_pr(
        12,
        "ENG-42-workflow",
        PullRequestState::Open,
        false,
        "{bot-uuid}",
    )?;
    let mut state = MachineState::empty(RunMode::Live, Timestamp::parse(NOW)?);
    state.upsert_adapter(adapter_result(
        AdapterId::Linear,
        Vec::new(),
        vec![ticket.clone()],
    )?);
    state.upsert_adapter(adapter_result(AdapterId::Bitbucket, vec![pr], Vec::new())?);
    let origin_id =
        seed_origin_decision(&mut state, "dec-pane", &ticket, case != "unsurfaced_origin")?;
    state
        .planning_mut()
        .executions
        .insert("ENG-42".to_owned(), execution("dec-pane", "term_1"));
    seed_pane_case_decision(&mut state, &ticket, &origin_id, case)?;

    let mut agents = vec![agent(
        "term_1",
        "w2",
        AgentStatus::Done,
        Some("acme-corp/web"),
        Some("ENG-42"),
    )?];
    if case == "multi_agent" {
        agents.push(AgentSnapshot::new(AgentSnapshotInput {
            terminal_id: HerdrId::parse("term_2")?,
            workspace_id: HerdrId::parse("w2")?,
            tab_id: HerdrId::parse("w2:t2")?,
            pane_id: HerdrId::parse("w2:p2")?,
            agent: Some(NonEmptyText::parse("codex")?),
            status: AgentStatus::Done,
            focused: false,
            revision: 1,
            state_change_seq: 1,
            completion_seq: Some(1),
            issue_key: None,
            repository: None,
        }));
    }
    let snapshot = herdr_snapshot(agents)?;
    let herdr = FakeHerdr::with_workspace("w2", AgentStatus::Done, checkout.clone(), true)?;
    let git = FakeGit::new(
        root,
        checkout,
        "git@bitbucket.org:acme-corp/web.git",
        "ENG-42-workflow",
    );
    let forge = FakeForge::default();
    run_close(
        &store,
        &mut state,
        &snapshot,
        &policy,
        &config,
        TabClosePorts {
            herdr: &herdr,
            git: &git,
            forge: &forge,
        },
    )?;

    assert!(herdr.closed.borrow().is_empty(), "case={case}");
    let expected_outcome = if case == "multi_agent" {
        "skipped:multiple_agents_in_workspace"
    } else {
        "skipped:pending_human_decision"
    };
    assert_eq!(
        state
            .tab_closes()
            .first()
            .and_then(|r| r.events.first())
            .map(|e| e.outcome.as_str()),
        Some(expected_outcome),
        "case={case}"
    );
    Ok(())
}

fn seed_pane_case_decision(
    state: &mut MachineState,
    ticket: &Ticket,
    origin_id: &DecisionId,
    case: &str,
) -> TestResult {
    match case {
        "declared_blocked" => {
            let id = DecisionId::parse("blocked-herdr")?;
            let herdr_ev: agent_supervisor_domain::EventId =
                "herdr:status=blocked:seq=2:terminal=term_1".parse()?;
            state.insert_pending_decision(DecisionRecord::new_pending(
                id.clone(),
                DecisionKind::parse("declared_blocked")?,
                vec![herdr_ev],
                NonEmptyText::parse("Blocked")?,
                Timestamp::parse(NOW)?,
            )?)?;
            state.set_decision_human_context(
                &id,
                HumanDecisionContext {
                    work_id: NonEmptyText::parse("ENG-42")?,
                    question: Some(NonEmptyText::parse("Need approval")?),
                },
            )?;
        }
        "finished_without_pr" => {
            let id = DecisionId::parse("finished-no-pr")?;
            state.insert_pending_decision(DecisionRecord::new_pending(
                id.clone(),
                DecisionKind::parse("finished_without_pr")?,
                vec![ticket.event_id()],
                NonEmptyText::parse("Missing PR")?,
                Timestamp::parse(NOW)?,
            )?)?;
            state.set_decision_human_context(
                &id,
                HumanDecisionContext {
                    work_id: NonEmptyText::parse("ENG-42")?,
                    question: Some(NonEmptyText::parse("Where should I push?")?),
                },
            )?;
        }
        "unsurfaced_origin" => {
            state.record_agent_question(
                origin_id,
                NonEmptyText::parse("Need clarification before merge?")?,
            )?;
        }
        _ => {}
    }
    Ok(())
}

#[test]
fn obsoleted_pr_execution_from_same_pass_still_closes_finished_workspace() -> TestResult {
    let dir = TempDir::new("obsoleted-pr-exec")?;
    let root = dir.path().join("repo");
    let checkout = dir.path().join("wt-pr-12");
    fs::create_dir_all(&root)?;
    fs::create_dir_all(&checkout)?;
    let store = StateStore::new(dir.path().join("state"), RunMode::Live);
    let (policy, config) = bitbucket_policy_and_config()?;

    let mut state = MachineState::empty(RunMode::Live, Timestamp::parse(NOW)?);
    state.upsert_adapter(adapter_result(
        AdapterId::Bitbucket,
        Vec::new(),
        Vec::new(),
    )?);
    let obsoleted = vec![(
        "pr:bitbucket:acme-corp/web#12".to_owned(),
        execution("dec-pr-12", "term_pr"),
    )];

    let snapshot = herdr_snapshot(vec![agent(
        "term_pr",
        "w2",
        AgentStatus::Done,
        Some("acme-corp/web"),
        None,
    )?])?;
    let herdr = FakeHerdr::with_workspace("w2", AgentStatus::Done, checkout.clone(), true)?;
    let git = FakeGit::new(
        root,
        checkout,
        "git@bitbucket.org:acme-corp/web.git",
        "feature-pr-12",
    );
    *git.in_remote_tracking.borrow_mut() = false;
    let forge = FakeForge::default();
    *forge.viewed_pr.borrow_mut() = Some(TabClosePullRequest {
        number: PullRequestNumber::new(12)?,
        state: PullRequestState::Merged,
        is_draft: false,
        head_ref_name: "feature-pr-12".to_owned(),
        head_ref_oid: CommitSha::parse(HEAD_SHA)?,
        author: Some("{bot-uuid}".to_owned()),
    });

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    close_finished_tabs_with_ports(
        &lock,
        &mut state,
        &snapshot,
        &policy,
        &config,
        &obsoleted,
        TabClosePorts {
            herdr: &herdr,
            git: &git,
            forge: &forge,
        },
    )?;
    lock.release()?;

    assert_eq!(*herdr.closed.borrow(), vec!["w2"]);
    assert!(herdr.removed.borrow().is_empty());
    assert_eq!(
        state
            .tab_closes()
            .first()
            .and_then(|r| r.events.first())
            .map(|e| e.outcome.as_str()),
        Some("workspace_closed:merged_pr")
    );
    Ok(())
}
