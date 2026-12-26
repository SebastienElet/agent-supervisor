mod git;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use agent_supervisor_domain::{
    ErrorCode, NonEmptyText, PartialError, PartialErrorScope, RepositoryId, TicketKey,
};
use serde_json::Value;

use super::{AgentStatus, HerdrError, HerdrId};

pub(super) const DEFAULT_GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const DEFAULT_GIT_DEADLINE: Duration = Duration::from_secs(5);

const MAX_CONCURRENT_GIT_READS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveWorktree {
    pub workspace_id: HerdrId,
    pub checkout_path: PathBuf,
    pub repo_root: Option<PathBuf>,
    pub agent_status: AgentStatus,
    pub repository: Option<RepositoryId>,
    pub issue_key: Option<TicketKey>,
}

pub(super) struct WorkspaceIdentity {
    pub repository: RepositoryId,
    pub issue: Option<TicketKey>,
    pub active: bool,
}

pub(super) struct GitReadOptions<'a> {
    pub program: &'a Path,
    pub command_timeout: Duration,
    pub overall_deadline: Duration,
}

pub(super) struct SessionEnrichment {
    pub identities: BTreeMap<HerdrId, WorkspaceIdentity>,
    pub active_worktrees: Vec<ActiveWorktree>,
    pub unresolved_workspaces: Vec<HerdrId>,
    pub partial_errors: Vec<PartialError>,
}

struct WorkspaceTask {
    workspace_id: Option<HerdrId>,
    checkout_path: PathBuf,
    repo_root: Option<PathBuf>,
    raw_status: AgentStatus,
}

enum WorkspaceResolution {
    Resolved {
        workspace_id: Option<HerdrId>,
        checkout_path: PathBuf,
        repo_root: Option<PathBuf>,
        status: AgentStatus,
        repository: Option<RepositoryId>,
        issue: Option<TicketKey>,
    },
    Unresolved {
        workspace_id: Option<HerdrId>,
        checkout_path: PathBuf,
        repo_root: Option<PathBuf>,
        error: HerdrError,
    },
}

pub(super) fn read(
    raw: &[u8],
    options: &GitReadOptions<'_>,
) -> Result<SessionEnrichment, HerdrError> {
    let value: Value = serde_json::from_slice(raw).map_err(HerdrError::InvalidJson)?;
    let tasks = collect_workspace_tasks(&value)?;
    if tasks.is_empty() {
        return Ok(SessionEnrichment {
            identities: BTreeMap::new(),
            active_worktrees: Vec::new(),
            unresolved_workspaces: Vec::new(),
            partial_errors: Vec::new(),
        });
    }

    let pass_deadline = Instant::now() + options.overall_deadline;
    let resolutions = resolve_all_tasks(&tasks, options, pass_deadline);

    let mut identities = BTreeMap::new();
    let mut active_worktrees = Vec::new();
    let mut unresolved_workspaces = Vec::new();
    let mut partial_errors = Vec::new();

    for resolution in resolutions {
        match resolution {
            WorkspaceResolution::Resolved {
                workspace_id: Some(id),
                checkout_path,
                repo_root,
                status,
                repository,
                issue,
            } => {
                let active = status != AgentStatus::Done;
                if active {
                    active_worktrees.push(ActiveWorktree {
                        workspace_id: id.clone(),
                        checkout_path,
                        repo_root,
                        agent_status: status,
                        repository: repository.clone(),
                        issue_key: issue.clone(),
                    });
                }
                if let Some(repository) = repository {
                    identities.insert(
                        id,
                        WorkspaceIdentity {
                            repository,
                            issue,
                            active,
                        },
                    );
                }
            }
            WorkspaceResolution::Unresolved {
                workspace_id: Some(id),
                checkout_path,
                repo_root,
                error,
            } => {
                active_worktrees.push(ActiveWorktree {
                    workspace_id: id.clone(),
                    checkout_path,
                    repo_root,
                    agent_status: AgentStatus::Unknown,
                    repository: None,
                    issue_key: None,
                });
                partial_errors.push(workspace_partial_error(id.clone(), &error)?);
                unresolved_workspaces.push(id);
            }
            WorkspaceResolution::Resolved {
                workspace_id: None, ..
            }
            | WorkspaceResolution::Unresolved {
                workspace_id: None, ..
            } => {}
        }
    }

    active_worktrees.sort_by(|left, right| left.workspace_id.cmp(&right.workspace_id));
    unresolved_workspaces.sort();
    unresolved_workspaces.dedup();
    partial_errors.sort_by(|left, right| {
        partial_error_workspace_key(left).cmp(partial_error_workspace_key(right))
    });

    Ok(SessionEnrichment {
        identities,
        active_worktrees,
        unresolved_workspaces,
        partial_errors,
    })
}

fn partial_error_workspace_key(error: &PartialError) -> &str {
    match error.scope() {
        PartialErrorScope::HerdrWorkspace { workspace_id } => workspace_id.as_str(),
        PartialErrorScope::PullRequest { .. }
        | PartialErrorScope::Repository { .. }
        | PartialErrorScope::GithubIssues { .. }
        | PartialErrorScope::GithubPullRequests { .. }
        | PartialErrorScope::Ticket { .. }
        | PartialErrorScope::Adapter => "",
    }
}

fn collect_workspace_tasks(value: &Value) -> Result<Vec<WorkspaceTask>, HerdrError> {
    let mut tasks = Vec::new();
    for workspace in value
        .pointer("/result/snapshot/workspaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(raw_path) = workspace
            .pointer("/worktree/checkout_path")
            .and_then(Value::as_str)
        else {
            continue;
        };
        let repo_root = workspace
            .pointer("/worktree/repo_root")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        let raw_status = workspace
            .get("agent_status")
            .cloned()
            .and_then(|value| serde_json::from_value::<AgentStatus>(value).ok())
            .unwrap_or(AgentStatus::Unknown);
        let workspace_id = workspace
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(HerdrId::parse)
            .transpose()?;
        tasks.push(WorkspaceTask {
            workspace_id,
            checkout_path: PathBuf::from(raw_path),
            repo_root,
            raw_status,
        });
    }
    Ok(tasks)
}

fn resolve_all_tasks(
    tasks: &[WorkspaceTask],
    options: &GitReadOptions<'_>,
    pass_deadline: Instant,
) -> Vec<WorkspaceResolution> {
    if tasks.len() <= 1 {
        return tasks
            .iter()
            .map(|task| resolve_workspace_task(task, options, pass_deadline))
            .collect();
    }

    let next_index = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(tasks.len()));
    let worker_count = tasks.len().min(MAX_CONCURRENT_GIT_READS);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let index = next_index.fetch_add(1, Ordering::Relaxed);
                    let Some(task) = tasks.get(index) else {
                        break;
                    };
                    let resolution = resolve_workspace_task(task, options, pass_deadline);
                    let mut guard = results
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.push(resolution);
                }
            });
        }
    });

    results
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn resolve_workspace_task(
    task: &WorkspaceTask,
    options: &GitReadOptions<'_>,
    pass_deadline: Instant,
) -> WorkspaceResolution {
    match git::read_workspace_git(
        task.workspace_id.as_ref(),
        &task.checkout_path,
        options,
        pass_deadline,
    ) {
        Ok((repository, issue)) => WorkspaceResolution::Resolved {
            workspace_id: task.workspace_id.clone(),
            checkout_path: task.checkout_path.clone(),
            repo_root: task.repo_root.clone(),
            status: task.raw_status,
            repository,
            issue,
        },
        Err(error) => WorkspaceResolution::Unresolved {
            workspace_id: task.workspace_id.clone(),
            checkout_path: task.checkout_path.clone(),
            repo_root: task.repo_root.clone(),
            error,
        },
    }
}

fn workspace_partial_error(
    workspace_id: HerdrId,
    error: &HerdrError,
) -> Result<PartialError, HerdrError> {
    let code_str = match error {
        HerdrError::GitCommandTimedOut { .. } => "herdr_git_command_timeout",
        HerdrError::GitDeadlineExceeded { .. } => "herdr_git_deadline_exceeded",
        HerdrError::EmptySnapshot
        | HerdrError::OutputTooLarge { .. }
        | HerdrError::InvalidUtf8(_)
        | HerdrError::InvalidJson(_)
        | HerdrError::ApiError { .. }
        | HerdrError::UnexpectedResponseType { .. }
        | HerdrError::InvalidSnapshot { .. }
        | HerdrError::Validation(_)
        | HerdrError::InvalidConfig { .. }
        | HerdrError::SpawnFailed { .. }
        | HerdrError::CommandFailed { .. }
        | HerdrError::TimedOut { .. }
        | HerdrError::GitCommandFailed { .. }
        | HerdrError::Io(_) => "herdr_git_metadata_failed",
    };
    let code = ErrorCode::parse(code_str)?;
    let message = NonEmptyText::parse(error.to_string())?;
    Ok(PartialError::new(
        PartialErrorScope::HerdrWorkspace { workspace_id },
        Some(code),
        message,
    ))
}
