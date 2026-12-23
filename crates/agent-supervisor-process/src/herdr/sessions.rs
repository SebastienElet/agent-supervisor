use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use super::{AgentStatus, HerdrError, HerdrId};
use crate::state::{RepositoryId, TicketKey};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveWorktree {
    pub workspace_id: HerdrId,
    pub checkout_path: PathBuf,
    pub agent_status: AgentStatus,
    pub repository: Option<RepositoryId>,
    pub issue_key: Option<TicketKey>,
}

pub(super) struct WorkspaceIdentity {
    pub repository: RepositoryId,
    pub issue: Option<TicketKey>,
    pub active: bool,
}

pub(super) fn read(
    raw: &[u8],
) -> Result<(BTreeMap<HerdrId, WorkspaceIdentity>, Vec<ActiveWorktree>), HerdrError> {
    let value: Value = serde_json::from_slice(raw).map_err(HerdrError::InvalidJson)?;
    let mut issues = BTreeMap::new();
    let mut active_worktrees = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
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
        let path = Path::new(raw_path);
        let status = workspace
            .get("agent_status")
            .cloned()
            .and_then(|value| serde_json::from_value::<AgentStatus>(value).ok())
            .unwrap_or(AgentStatus::Unknown);
        let active = status != AgentStatus::Done;
        let workspace_id = workspace
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(HerdrId::parse)
            .transpose()?;
        let (repository, issue) = read_workspace_git(path, deadline)?;
        if let Some(id) = workspace_id {
            if active {
                active_worktrees.push(ActiveWorktree {
                    workspace_id: id.clone(),
                    checkout_path: PathBuf::from(raw_path),
                    agent_status: status,
                    repository: repository.clone(),
                    issue_key: issue.clone(),
                });
            }
            if let Some(repository) = repository {
                issues.insert(
                    id,
                    WorkspaceIdentity {
                        repository,
                        issue,
                        active,
                    },
                );
            }
        }
    }
    active_worktrees.sort_by(|left, right| left.workspace_id.cmp(&right.workspace_id));
    Ok((issues, active_worktrees))
}

fn read_workspace_git(
    path: &Path,
    deadline: Instant,
) -> Result<(Option<RepositoryId>, Option<TicketKey>), HerdrError> {
    if !path.is_absolute() || !path.is_dir() {
        return Ok((None, None));
    }
    let Some(remote) = git_read(
        path,
        &["config", "--local", "--get", "remote.origin.url"],
        deadline,
    )?
    else {
        return Ok((None, None));
    };
    let Some(repo) = remote
        .strip_prefix("git@github.com:")
        .or_else(|| remote.strip_prefix("https://github.com/"))
        .or_else(|| remote.strip_prefix("ssh://git@github.com/"))
    else {
        return Ok((None, None));
    };
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let Ok(repository) = RepositoryId::parse(repo) else {
        return Ok((None, None));
    };
    if repo.split('/').count() != 2 {
        return Ok((None, None));
    }
    let branch = git_read(
        path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        deadline,
    )?;
    let issue = branch
        .as_deref()
        .and_then(issue_number)
        .map(|number| TicketKey::parse(format!("{repo}#{number}")))
        .transpose()?;
    Ok((Some(repository), issue))
}

fn issue_number(branch: &str) -> Option<u64> {
    let suffix = branch
        .strip_prefix("issue-")
        .or_else(|| branch.strip_prefix("issue/"))
        .or_else(|| branch.strip_prefix("issues/"))?;
    let number = suffix.split(['-', '/']).next()?;
    if number.starts_with('0') {
        return None;
    }
    number.parse().ok().filter(|number| *number > 0)
}

fn git_read(
    path: &Path,
    args: &[&str],
    pass_deadline: Instant,
) -> Result<Option<String>, HerdrError> {
    let mut child = Command::new("git")
        .arg("--no-optional-locks")
        .args(["-c", "core.fsmonitor=false", "-C"])
        .arg(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(HerdrError::Io)?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HerdrError::Io(io::Error::other("missing git output")))?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.take(4097).read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = pass_deadline.min(Instant::now() + Duration::from_secs(1));
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(HerdrError::TimedOut {
                    timeout: Duration::from_secs(1),
                });
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(HerdrError::Io(error));
            }
        }
    };
    let output = reader
        .join()
        .map_err(|_| HerdrError::Io(io::Error::other("git reader failed")))?
        .map_err(HerdrError::Io)?;
    let status = outcome?;
    if output.len() > 4096 {
        return Err(HerdrError::OutputTooLarge { limit: 4096 });
    }
    if !status.success() {
        return Ok(None);
    }
    let output = String::from_utf8(output)
        .map_err(|_| HerdrError::Io(io::Error::other("invalid git output")))?;
    Ok(Some(output.trim().to_owned()))
}
