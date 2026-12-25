use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use agent_supervisor_domain::{RepositoryId, TicketKey};
use serde_json::Value;

use crate::command::{CommandOptions, ProcessError, StreamPolicy, execute_command_raw};

use super::{AgentStatus, HerdrError, HerdrId};

const GIT_READ_TIMEOUT: Duration = Duration::from_secs(1);
const GIT_READ_LIMIT_BYTES: usize = 4096;
const GIT_POLL_INTERVAL: Duration = Duration::from_millis(5);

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
        let repo_root = workspace
            .pointer("/worktree/repo_root")
            .and_then(Value::as_str)
            .map(PathBuf::from);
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
                    repo_root,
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
    let Some((repository, is_github)) = parse_remote_repository(&remote) else {
        return Ok((None, None));
    };
    let branch = git_read(
        path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        deadline,
    )?;
    let issue = if is_github {
        branch
            .as_deref()
            .and_then(|branch| {
                issue_number(branch)
                    .map(|number| format!("{repository}#{number}"))
                    .or_else(|| linear_issue_key(branch).map(str::to_owned))
            })
            .map(TicketKey::parse)
            .transpose()?
    } else {
        branch
            .as_deref()
            .and_then(linear_issue_key)
            .map(TicketKey::parse)
            .transpose()?
    };
    Ok((Some(repository), issue))
}

fn parse_remote_repository(remote: &str) -> Option<(RepositoryId, bool)> {
    let remote = remote.trim();
    let (path, is_github) = if let Some(rest) = remote
        .strip_prefix("git@github.com:")
        .or_else(|| remote.strip_prefix("ssh://git@github.com/"))
        .or_else(|| strip_https_host(remote, "github.com"))
    {
        (rest, true)
    } else {
        let rest = remote
            .strip_prefix("git@bitbucket.org:")
            .or_else(|| remote.strip_prefix("ssh://git@bitbucket.org/"))
            .or_else(|| strip_https_host(remote, "bitbucket.org"))?;
        (rest, false)
    };
    let repo = path.trim_end_matches('/');
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if repo.split('/').count() != 2 {
        return None;
    }
    let repository = RepositoryId::parse(repo).ok()?;
    Some((repository, is_github))
}

fn strip_https_host<'a>(remote: &'a str, host: &str) -> Option<&'a str> {
    let rest = remote.strip_prefix("https://")?;
    let (authority, path) = rest.split_once('/')?;
    if authority == host {
        return Some(path);
    }
    let (userinfo, actual_host) = authority.rsplit_once('@')?;
    if !userinfo.is_empty() && actual_host == host {
        Some(path)
    } else {
        None
    }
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

fn linear_issue_key(branch: &str) -> Option<&str> {
    let (prefix, rest) = branch.split_once('-')?;
    if prefix.is_empty()
        || !prefix.as_bytes().first()?.is_ascii_uppercase()
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return None;
    }
    let number = rest.split(['-', '/']).next()?;
    if number.is_empty() || number.starts_with('0') || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let key_len = prefix.len() + 1 + number.len();
    branch.get(..key_len)
}

fn git_read(
    path: &Path,
    args: &[&str],
    pass_deadline: Instant,
) -> Result<Option<String>, HerdrError> {
    let remaining = pass_deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HerdrError::TimedOut {
            timeout: GIT_READ_TIMEOUT,
        });
    }

    let mut command = Command::new("git");
    command
        .arg("--no-optional-locks")
        .args(["-c", "core.fsmonitor=false", "-C"])
        .arg(path)
        .args(args);
    let options = CommandOptions::new(remaining.min(GIT_READ_TIMEOUT))
        .with_stdout(StreamPolicy::Reject {
            max_bytes: GIT_READ_LIMIT_BYTES,
        })
        .with_stderr(StreamPolicy::Discard)
        .with_poll_interval(GIT_POLL_INTERVAL);

    let output = execute_command_raw(&mut command, None, options).map_err(|err| match err {
        ProcessError::TimedOut { .. } => HerdrError::TimedOut {
            timeout: GIT_READ_TIMEOUT,
        },
        ProcessError::OutputTooLarge { limit_bytes } => {
            HerdrError::OutputTooLarge { limit: limit_bytes }
        }
        ProcessError::SpawnFailed(source)
        | ProcessError::StdinWrite(source)
        | ProcessError::Io(source) => HerdrError::Io(source),
    })?;

    if output.exit_code != Some(0) {
        return Ok(None);
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| HerdrError::Io(io::Error::other("invalid git output")))?;
    Ok(Some(stdout.trim().to_owned()))
}
