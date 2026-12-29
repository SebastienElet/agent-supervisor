mod dispatch;
mod remote;

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_domain::CommitSha;
#[cfg(test)]
use agent_supervisor_domain::Forge;

#[cfg(test)]
use crate::command::TextCommandRunner;
use crate::command::{CommandOutput, RunnerError, execute_command};

pub use dispatch::{GitDispatchPort, JsonGitAdapter};
pub(crate) use remote::parse_forge_remote;
use remote::parse_porcelain_worktree_entries;
pub use remote::{bitbucket_repository, github_repository};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub locked: bool,
}

pub trait GitRepositoryPort {
    /// # Errors
    /// Returns a machine-readable reason if Git inspection fails.
    fn origin_url(&self, root: &Path) -> Result<String, String>;

    /// # Errors
    /// Returns a machine-readable reason if worktree discovery fails.
    fn worktrees(&self, root: &Path) -> Result<Vec<GitWorktree>, String>;

    /// # Errors
    /// Returns a machine-readable reason if reading the checkout HEAD fails.
    fn head(&self, path: &Path) -> Result<CommitSha, String>;

    /// # Errors
    /// Returns a machine-readable reason if reading remote-tracking refs fails.
    fn remote_contains(&self, path: &Path, head: &CommitSha) -> Result<bool, String>;

    /// # Errors
    /// Returns a machine-readable reason if checking worktree cleanliness fails.
    fn is_worktree_clean(&self, path: &Path) -> Result<bool, String>;
}

#[derive(Debug, Clone, Copy)]
pub struct SystemGitAdapter {
    pub timeout: Duration,
}

pub(crate) fn sanitized_git_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_")
            && key != "GIT_CONFIG_GLOBAL"
            && key != "GIT_CONFIG_NOSYSTEM"
        {
            command.env_remove(key);
        }
    }
    command.env("GIT_TERMINAL_PROMPT", "0").args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
    ]);
    command
}

pub(crate) fn git_command_in(root: &Path, args: &[&str]) -> Command {
    let mut command = sanitized_git_command(Path::new("git"));
    command.arg("-C").arg(root).args(args);
    command
}

impl SystemGitAdapter {
    fn execute(&self, command: &mut Command) -> Result<CommandOutput, String> {
        execute_command(command, self.timeout).map_err(|error| error.as_code().to_owned())
    }

    fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = git_command_in(root, args);
        self.execute(&mut command)
    }

    fn read(&self, root: &Path, args: &[&str]) -> Result<String, String> {
        let result = self.git(root, args)?;
        if result.exit_code != Some(0) || !result.stderr.is_empty() {
            return Err("git_inspection_failed".to_owned());
        }
        Ok(result.stdout)
    }
}

impl GitRepositoryPort for SystemGitAdapter {
    fn origin_url(&self, root: &Path) -> Result<String, String> {
        self.read(root, &["config", "--local", "--get", "remote.origin.url"])
    }

    fn worktrees(&self, root: &Path) -> Result<Vec<GitWorktree>, String> {
        let raw = self.read(root, &["worktree", "list", "--porcelain", "-z"])?;
        let mut worktrees = Vec::new();
        for parsed in parse_porcelain_worktree_entries(&raw) {
            let (path, fields) = parsed.ok_or("invalid_worktree_list")?;
            let mut worktree = GitWorktree {
                path: PathBuf::from(path),
                branch: None,
                locked: false,
            };
            for field in fields {
                if let Some(branch) = field.strip_prefix("branch refs/heads/") {
                    worktree.branch = Some(branch.to_owned());
                }
                if field == "locked" || field.starts_with("locked ") {
                    worktree.locked = true;
                }
            }
            worktrees.push(worktree);
        }
        if worktrees.is_empty() {
            return Err("invalid_worktree_list".to_owned());
        }
        Ok(worktrees)
    }

    fn head(&self, path: &Path) -> Result<CommitSha, String> {
        let head = self.read(path, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        CommitSha::parse(head.trim()).map_err(|_| "invalid_checkout_head".to_owned())
    }

    fn remote_contains(&self, path: &Path, head: &CommitSha) -> Result<bool, String> {
        let refs = self.read(
            path,
            &[
                "for-each-ref",
                "--format=%(symref) %(refname)",
                "--contains",
                head.as_str(),
                "refs/remotes/",
            ],
        )?;
        Ok(refs.lines().any(|line| line.starts_with(" refs/remotes/")))
    }

    fn is_worktree_clean(&self, path: &Path) -> Result<bool, String> {
        let status = self.read(
            path,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        )?;
        Ok(status.is_empty())
    }
}

pub trait GitDiffReadPort {
    /// Executes a read-only Git diff/inspection command in `root` with canonical diff settings.
    ///
    /// # Errors
    /// Returns a machine-readable reason if spawning, execution, timeout, or stderr check fails.
    fn read(&self, root: &Path, args: &[&str]) -> Result<String, &'static str>;
}

impl GitDiffReadPort for SystemGitAdapter {
    fn read(&self, root: &Path, args: &[&str]) -> Result<String, &'static str> {
        let mut command = sanitized_git_command(Path::new("git"));
        command
            .args([
                "-c",
                "core.quotepath=false",
                "-c",
                "diff.mnemonicPrefix=false",
                "-c",
                "diff.noprefix=false",
                "-c",
                "diff.renames=true",
                "-C",
            ])
            .arg(root)
            .args(args);
        let output = execute_command(&mut command, self.timeout).map_err(|error| match error {
            RunnerError::TimedOut { .. } => "git_timeout",
            RunnerError::OutputTooLarge { .. } => "git_output_too_large",
            RunnerError::InvalidUtf8 => "git_invalid_utf8",
            RunnerError::SpawnFailed(_) | RunnerError::Io(_) => "git_unavailable",
        })?;
        if output.exit_code != Some(0) || !output.stderr.is_empty() {
            return Err("git_command_failed");
        }
        Ok(output.stdout)
    }
}

#[cfg(test)]
mod tests;
