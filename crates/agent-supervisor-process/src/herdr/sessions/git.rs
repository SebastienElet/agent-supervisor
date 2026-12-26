use std::{
    io,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use agent_supervisor_domain::{RepositoryId, TicketKey};

use crate::command::{CommandOptions, ProcessError, StreamPolicy, execute_command_raw};

use super::super::{HerdrError, HerdrId};
use super::GitReadOptions;

const MAX_GIT_TIMEOUT_RETRIES: usize = 1;
const GIT_READ_LIMIT_BYTES: usize = 4096;
const GIT_STDERR_LIMIT_BYTES: usize = 4096;
const GIT_POLL_INTERVAL: Duration = Duration::from_millis(5);
const CMD_REMOTE_ORIGIN: &str = "config --local --get remote.origin.url";
const CMD_SYMBOLIC_HEAD: &str = "symbolic-ref --quiet --short HEAD";

pub(super) fn read_workspace_git(
    workspace_id: Option<&HerdrId>,
    path: &Path,
    options: &GitReadOptions<'_>,
    deadline: Instant,
) -> Result<(Option<RepositoryId>, Option<TicketKey>), HerdrError> {
    if !path.is_absolute() || !path.is_dir() {
        return Ok((None, None));
    }
    let Some(remote) = git_read(
        workspace_id,
        path,
        CMD_REMOTE_ORIGIN,
        &["config", "--local", "--get", "remote.origin.url"],
        options,
        deadline,
    )?
    else {
        return Ok((None, None));
    };
    let Some((repository, is_github)) = parse_remote_repository(&remote) else {
        return Ok((None, None));
    };
    let branch = git_read(
        workspace_id,
        path,
        CMD_SYMBOLIC_HEAD,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        options,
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
    workspace_id: Option<&HerdrId>,
    path: &Path,
    command_label: &'static str,
    args: &[&str],
    options: &GitReadOptions<'_>,
    pass_deadline: Instant,
) -> Result<Option<String>, HerdrError> {
    for attempt in 0..=MAX_GIT_TIMEOUT_RETRIES {
        let remaining = pass_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(HerdrError::GitDeadlineExceeded {
                workspace_id: workspace_id.cloned(),
                deadline: options.overall_deadline,
            });
        }
        let limited_by_deadline = remaining < options.command_timeout;
        let effective_timeout = remaining.min(options.command_timeout);
        let mut command = build_git_command(options.program, path, args);
        let cmd_options = CommandOptions::new(effective_timeout)
            .with_stdout(StreamPolicy::Reject {
                max_bytes: GIT_READ_LIMIT_BYTES,
            })
            .with_stderr(StreamPolicy::Truncate {
                max_bytes: GIT_STDERR_LIMIT_BYTES,
            })
            .with_poll_interval(GIT_POLL_INTERVAL);

        match execute_command_raw(&mut command, None, cmd_options) {
            Ok(output) => {
                return interpret_git_output(workspace_id, command_label, output);
            }
            Err(ProcessError::TimedOut { .. }) => {
                if limited_by_deadline {
                    return Err(HerdrError::GitDeadlineExceeded {
                        workspace_id: workspace_id.cloned(),
                        deadline: options.overall_deadline,
                    });
                }
                let has_budget_for_retry = attempt < MAX_GIT_TIMEOUT_RETRIES
                    && !pass_deadline
                        .saturating_duration_since(Instant::now())
                        .is_zero();
                if has_budget_for_retry {
                    continue;
                }
                return Err(HerdrError::GitCommandTimedOut {
                    workspace_id: workspace_id.cloned(),
                    command: command_label,
                    timeout: options.command_timeout,
                });
            }
            Err(ProcessError::OutputTooLarge { limit_bytes }) => {
                return Err(HerdrError::OutputTooLarge { limit: limit_bytes });
            }
            Err(
                ProcessError::SpawnFailed(source)
                | ProcessError::StdinWrite(source)
                | ProcessError::Io(source),
            ) => return Err(HerdrError::Io(source)),
        }
    }

    Err(HerdrError::GitCommandTimedOut {
        workspace_id: workspace_id.cloned(),
        command: command_label,
        timeout: options.command_timeout,
    })
}

fn build_git_command(program: &Path, path: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_")
            && key != "GIT_CONFIG_GLOBAL"
            && key != "GIT_CONFIG_NOSYSTEM"
        {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    #[cfg(unix)]
    command.env("GIT_CONFIG_GLOBAL", "/dev/null");
    command
        .arg("--no-optional-locks")
        .args(["-c", "core.fsmonitor=false", "-C"])
        .arg(path)
        .args(args);
    command
}

fn interpret_git_output(
    workspace_id: Option<&HerdrId>,
    command_label: &'static str,
    output: crate::command::RawCommandOutput,
) -> Result<Option<String>, HerdrError> {
    if output.exit_code == Some(0) {
        let stdout = String::from_utf8(output.stdout)
            .map_err(|_| HerdrError::Io(io::Error::other("invalid git output")))?;
        return Ok(Some(stdout.trim().to_owned()));
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.exit_code == Some(1) && stderr.is_empty() {
        return Ok(None);
    }
    if output.exit_code == Some(128)
        && (stderr.contains("--local can only be used inside a git repository")
            || stderr.contains("not a git repository"))
    {
        return Ok(None);
    }
    Err(HerdrError::GitCommandFailed {
        workspace_id: workspace_id.cloned(),
        command: command_label,
        status_code: output.exit_code,
        stderr,
    })
}
