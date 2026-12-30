use std::{
    cell::{Cell, RefCell},
    error::Error,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CommitSha,
    ConsumptionUnit, ExternalId, Forge, HerdrId, NonEmptyText, PullRequest, PullRequestInput,
    PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Ticket, Timestamp,
};
use agent_supervisor_forge::cleanup::{
    CleanupAuthor, CleanupForgePort, CleanupIssue, CleanupPullRequestSummary,
};
use agent_supervisor_process::{
    git::{GitRepositoryPort, GitWorktree},
    herdr::{AgentStatus, HerdrWorkspacePort, WorkspaceSummary, WorkspaceWorktree},
};
use agent_supervisor_runtime::run::{AdapterSource, RunError};

pub(super) type TestResult<T = ()> = Result<T, Box<dyn Error>>;
pub(super) const REPO: &str = "example/service";
pub(super) const BRANCH: &str = "issue-1-feature";
pub(super) const ACTOR: &str = "work-bot";
pub(super) const NOW: &str = "2026-01-02T03:04:05Z";
pub(super) const LEGACY_NAME: &str = "work-bot-11fab5852416ab7d60efcf";
pub(super) const LEGACY_LABEL: &str = "service#1";

pub(super) struct Git {
    pub root: PathBuf,
    pub tree: PathBuf,
    pub forge: Forge,
    pub clean: bool,
    pub pushed: bool,
    pub head: CommitSha,
    pub linked: bool,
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

pub(super) struct Herdr {
    pub workspaces: RefCell<Vec<WorkspaceSummary>>,
    pub closed: RefCell<Vec<HerdrId>>,
    pub fail: Cell<bool>,
}

impl Herdr {
    pub(super) fn new(workspace: HerdrId, terminal: HerdrId, tree: PathBuf) -> TestResult<Self> {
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
                    repo_root: None,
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

pub(super) struct Github {
    pub prs: Vec<CleanupPullRequestSummary>,
    pub verdict_heads: Vec<CommitSha>,
}

impl Github {
    pub(super) const fn new() -> Self {
        Self {
            prs: Vec::new(),
            verdict_heads: Vec::new(),
        }
    }
}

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
        branch: &str,
    ) -> Result<Vec<CleanupPullRequestSummary>, String> {
        Ok(self
            .prs
            .iter()
            .filter(|row| row.pull_request.head_ref_name == branch)
            .cloned()
            .collect())
    }

    fn review_verdict_published(
        &self,
        _: &RepositoryId,
        _: PullRequestNumber,
        head: &CommitSha,
        _: &[&str],
    ) -> Result<bool, String> {
        Ok(self.verdict_heads.contains(head))
    }
}

pub(super) struct Linear(pub Ticket);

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

pub(super) struct Bitbucket;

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

pub(super) fn adapter(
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

pub(super) struct PrFixtureSpec<'a> {
    pub forge: Forge,
    pub number: u64,
    pub title: &'a str,
    pub destination_branch: Option<&'a str>,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_sha: CommitSha,
    pub author: &'a str,
    pub updated_at: Timestamp,
    pub requested_reviewers: Option<Vec<ActorId>>,
    pub review_viewer: Option<&'a str>,
}

pub(super) fn make_pull_request(spec: PrFixtureSpec<'_>) -> TestResult<PullRequest> {
    Ok(PullRequest::new(PullRequestInput {
        forge: spec.forge,
        repository: RepositoryId::parse(REPO)?,
        number: PullRequestNumber::new(spec.number)?,
        title: NonEmptyText::parse(spec.title)?,
        source_branch: Some(NonEmptyText::parse(BRANCH)?),
        destination_branch: spec
            .destination_branch
            .map(NonEmptyText::parse)
            .transpose()?,
        state: spec.state,
        is_draft: spec.is_draft,
        head_sha: spec.head_sha,
        author: ActorId::parse(spec.author)?,
        updated_at: spec.updated_at,
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        requested_reviewers: spec.requested_reviewers,
        reviewer_assignments: None,
        review_viewer: spec.review_viewer.map(ActorId::parse).transpose()?,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?)
}
