use std::{collections::BTreeMap, fs};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, CommitSha, ExternalId, Forge, HerdrId, NonEmptyText,
    PullRequestNumber, RepositoryId, SchedulingMetadata, Ticket, TicketInput, TicketKey,
    TicketState, Timestamp, Tracker,
};
use agent_supervisor_forge::cleanup::{
    CleanupAuthor, CleanupPullRequest, CleanupPullRequestSummary,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::herdr::{AgentStatus, HerdrSnapshot};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    inspection::read_snapshot_at,
    plan::PlanPolicy,
    run::AdapterSource,
};
use agent_supervisor_store::{
    cleanup::{SessionCleanup, WorkspaceLaunch},
    planning::{CompletionConfirmation, Execution},
    store::{MachineState, RunLock, RunLockAcquisition, RunMode, StateStore},
};

use crate::temp::TempDir;

use super::ports::{ACTOR, BRANCH, Git, Github, Herdr, NOW, REPO, TestResult, adapter};

pub(super) struct Fixture {
    pub dir: TempDir,
    pub store: StateStore,
    pub state: MachineState,
    pub herdr: Herdr,
    pub git: Git,
    pub github: Github,
    pub work: String,
    pub policy: PlanPolicy,
    pub adapters: Vec<AdapterResult>,
}

impl Fixture {
    pub(super) fn new(mode: RunMode, forge: Forge, work: &str) -> TestResult<Self> {
        let dir = TempDir::new("session-close-test")?;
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
                runtime: agent_supervisor_domain::HerdrRuntime::Tui,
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
                    runtime: agent_supervisor_domain::HerdrRuntime::Tui,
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
            github: Github::new(),
            work: work.to_owned(),
            policy,
            adapters: vec![adapter(source, time, Vec::new(), Vec::new())?],
        })
    }

    pub(super) fn github_pr(&mut self, state: &str, draft: bool, author: &str) -> TestResult {
        self.github.prs = vec![CleanupPullRequestSummary {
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
                base_ref_name: None,
                merge_commit: None,
            },
        }];
        Ok(())
    }

    pub(super) fn linear_ticket(&self, state: &str) -> TestResult<Ticket> {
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

    pub(super) fn make_legacy(&mut self, agent_name: &str, label: &str) -> TestResult {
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

    pub(super) fn snapshot(status: AgentStatus, unresolved: bool) -> TestResult<HerdrSnapshot> {
        super::snapshot_with_seq(status, unresolved, Some(1))
    }

    pub(super) fn snapshot_with_seq(
        status: AgentStatus,
        unresolved: bool,
        completion_seq: Option<u64>,
    ) -> TestResult<HerdrSnapshot> {
        super::snapshot_with_seq(status, unresolved, completion_seq)
    }

    pub(super) fn lock(&self) -> TestResult<RunLock> {
        let RunLockAcquisition::Acquired(lock) = self.store.try_acquire_run_lock()? else {
            return Err("unexpected busy run lock".into());
        };
        Ok(lock)
    }

    pub(super) fn save_and_release(&self) -> TestResult {
        let lock = self.lock()?;
        lock.save_state(&self.state)?;
        lock.release()?;
        Ok(())
    }

    pub(super) fn pass(
        &mut self,
        status: AgentStatus,
        unresolved: bool,
        sources: &[&dyn AdapterSource],
    ) -> TestResult {
        self.pass_with_seq(status, unresolved, Some(1), sources)
    }

    pub(super) fn pass_with_seq(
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

    pub(super) fn pass_done(&mut self) -> TestResult {
        self.pass(AgentStatus::Done, false, &[])
    }

    pub(super) fn outcomes(&self) -> TestResult<Vec<String>> {
        let status = read_snapshot_at(&self.store, Some(NOW))?.status;
        status
            .get("cleanup_events")
            .and_then(serde_json::Value::as_array)
            .ok_or("cleanup events")?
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
