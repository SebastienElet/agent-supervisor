use std::{
    io,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use agent_supervisor_domain::{RepositoryId, TicketKey};

use crate::{
    command::{CommandOptions, ProcessError, StreamPolicy, execute_command_raw},
    git::{parse_forge_remote, sanitized_git_command},
};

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
    let Some((repo, is_github)) = parse_forge_remote(&remote) else {
        return Ok((None, None));
    };
    let Ok(repository) = RepositoryId::parse(repo) else {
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
    let issue = branch
        .as_deref()
        .and_then(|branch| branch_issue_key(branch, &repository, is_github))
        .map(TicketKey::parse)
        .transpose()?;
    Ok((Some(repository), issue))
}

fn branch_issue_key(branch: &str, repository: &RepositoryId, is_github: bool) -> Option<String> {
    if is_github && let Some(number) = issue_number(branch) {
        return Some(format!("{repository}#{number}"));
    }
    linear_issue_key(branch).map(str::to_owned)
}

fn issue_number(branch: &str) -> Option<u64> {
    let suffix = ["issue-", "issue/", "issues/"]
        .into_iter()
        .find_map(|prefix| branch.strip_prefix(prefix))?;
    let number = suffix.split(['-', '/']).next()?;
    if number.starts_with('0') {
        return None;
    }
    number.parse().ok().filter(|number| *number > 0)
}

fn linear_issue_key(branch: &str) -> Option<&str> {
    let (prefix, rest) = branch.split_once('-')?;
    let valid_prefix = prefix
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_uppercase)
        && prefix
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
    let number = rest.split(['-', '/']).next()?;
    let valid_number = !number.is_empty()
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit());
    if !valid_prefix || !valid_number {
        return None;
    }
    branch.get(..prefix.len() + 1 + number.len())
}

fn git_read(
    workspace_id: Option<&HerdrId>,
    path: &Path,
    command_label: &'static str,
    args: &[&str],
    options: &GitReadOptions<'_>,
    pass_deadline: Instant,
) -> Result<Option<String>, HerdrError> {
    let mut attempt = 0;
    loop {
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
            Ok(output) => return interpret_git_output(workspace_id, command_label, output),
            Err(ProcessError::TimedOut { .. }) => {
                if limited_by_deadline {
                    return Err(HerdrError::GitDeadlineExceeded {
                        workspace_id: workspace_id.cloned(),
                        deadline: options.overall_deadline,
                    });
                }
                let can_retry = attempt < MAX_GIT_TIMEOUT_RETRIES
                    && !pass_deadline
                        .saturating_duration_since(Instant::now())
                        .is_zero();
                if can_retry {
                    attempt += 1;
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
}

fn build_git_command(program: &Path, path: &Path, args: &[&str]) -> Command {
    let mut command = sanitized_git_command(program);
    command.env("GIT_CONFIG_NOSYSTEM", "1");
    #[cfg(unix)]
    command.env("GIT_CONFIG_GLOBAL", "/dev/null");
    command.arg("-C").arg(path).args(args);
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
    let ignorable = (output.exit_code == Some(1) && stderr.is_empty())
        || (output.exit_code == Some(128)
            && (stderr.contains("--local can only be used inside a git repository")
                || stderr.contains("not a git repository")));
    if ignorable {
        return Ok(None);
    }
    Err(HerdrError::GitCommandFailed {
        workspace_id: workspace_id.cloned(),
        command: command_label,
        status_code: output.exit_code,
        stderr,
    })
}
