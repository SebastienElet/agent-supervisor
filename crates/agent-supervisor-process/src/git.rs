use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_domain::{CommitSha, Forge};

use crate::command::{CommandOutput, RunnerError, TextCommandRunner, execute_command};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub locked: bool,
}

#[must_use]
pub fn github_repository(remote: &str) -> Option<&str> {
    let remote = remote.trim();
    let repository = remote
        .strip_prefix("git@github.com:")
        .or_else(|| remote.strip_prefix("https://github.com/"))
        .or_else(|| remote.strip_prefix("ssh://git@github.com/"))?;
    Some(repository.strip_suffix(".git").unwrap_or(repository))
}

#[must_use]
pub fn bitbucket_repository(remote: &str) -> Option<&str> {
    let remote = remote.trim();
    let repository = remote
        .strip_prefix("git@bitbucket.org:")
        .or_else(|| remote.strip_prefix("ssh://git@bitbucket.org/"))
        .or_else(|| strip_https_host(remote, "bitbucket.org"))?;
    let repository = repository.trim_end_matches('/');
    let repository = repository.strip_suffix(".git").unwrap_or(repository);
    (repository.split('/').count() == 2 && repository.split('/').all(|segment| !segment.is_empty()))
        .then_some(repository)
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

impl SystemGitAdapter {
    fn execute(&self, command: &mut Command) -> Result<CommandOutput, String> {
        execute_command(command, self.timeout).map_err(|error| {
            match error {
                RunnerError::TimedOut { .. } => "command_timeout",
                RunnerError::OutputTooLarge { .. } => "command_output_too_large",
                RunnerError::InvalidUtf8 => "command_invalid_utf8",
                RunnerError::SpawnFailed(_) | RunnerError::Io(_) => "command_unavailable",
            }
            .to_owned()
        })
    }

    fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = Command::new("git");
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
            .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-C"])
            .arg(root)
            .args(args);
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
        for entry in raw.split("\0\0").filter(|entry| !entry.is_empty()) {
            let mut fields = entry.split('\0');
            let path = fields
                .next()
                .and_then(|field| field.strip_prefix("worktree "))
                .ok_or("invalid_worktree_list")?;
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
        let mut command = Command::new("git");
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
            .args([
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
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

pub trait GitDispatchPort {
    /// # Errors
    /// Returns an error if listing worktrees fails or produces malformed output.
    fn worktree_path(&self, cwd: &Path, branch: &str) -> Result<Option<PathBuf>, String>;

    /// # Errors
    /// Returns an error if listing worktrees fails or produces malformed output.
    fn worktree_exists(&self, cwd: &Path, branch: &str) -> Result<bool, String>;

    /// # Errors
    /// Returns an error if reading the current branch fails.
    fn current_branch(&self, path: &str) -> Result<String, String>;

    /// # Errors
    /// Returns an error if reading `remote.origin.url` fails.
    fn repository_matches(
        &self,
        path: &str,
        forge: Forge,
        repository: &str,
    ) -> Result<bool, String>;

    /// # Errors
    /// Returns an error if reading or validating the local `HEAD` commit fails.
    fn head_commit(&self, path: &str) -> Result<CommitSha, String>;

    /// # Errors
    /// Returns an error if executing Git fails (as opposed to the commit being absent).
    fn commit_exists(&self, cwd: &Path, commit: &CommitSha) -> Result<bool, String>;

    /// # Errors
    /// Returns an error if checking working tree status fails.
    fn is_worktree_clean(&self, path: &str) -> Result<bool, String>;

    /// Fetches `refspec` from `origin` and returns the resolved `FETCH_HEAD` commit.
    ///
    /// # Errors
    /// Returns an error if fetching or resolving `FETCH_HEAD` fails.
    fn fetch_ref(&self, cwd: &Path, refspec: &str) -> Result<CommitSha, String>;

    /// # Errors
    /// Returns an error if executing Git fails (as opposed to non-ancestry).
    fn is_ancestor(&self, path: &str, ancestor: &str, descendant: &str) -> Result<bool, String>;

    /// # Errors
    /// Returns an error if fast-forwarding to `target` fails.
    fn merge_ff_only(&self, path: &str, target: &str) -> Result<(), String>;
}

pub struct JsonGitAdapter<'a> {
    pub commands: &'a dyn TextCommandRunner,
}

impl GitDispatchPort for JsonGitAdapter<'_> {
    fn worktree_path(&self, cwd: &Path, branch: &str) -> Result<Option<PathBuf>, String> {
        let listing = self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                cwd.to_string_lossy().into_owned(),
                "worktree".to_owned(),
                "list".to_owned(),
                "--porcelain".to_owned(),
                "-z".to_owned(),
            ],
        )?;
        if !listing.starts_with("worktree ") || !listing.ends_with("\0\0") {
            return Err("invalid Git worktree listing".to_owned());
        }
        let expected = format!("branch refs/heads/{branch}");
        for entry in listing.split("\0\0").filter(|entry| !entry.is_empty()) {
            let mut fields = entry.split('\0');
            let path = fields
                .next()
                .and_then(|field| field.strip_prefix("worktree "))
                .ok_or("invalid Git worktree entry")?;
            if fields.any(|field| field == expected)
                || (Path::new(path).is_dir()
                    && self
                        .current_branch(path)
                        .is_ok_and(|current| current == branch))
            {
                return Ok(Some(PathBuf::from(path)));
            }
        }
        Ok(None)
    }

    fn worktree_exists(&self, cwd: &Path, branch: &str) -> Result<bool, String> {
        Ok(self.worktree_path(cwd, branch)?.is_some())
    }

    fn current_branch(&self, path: &str) -> Result<String, String> {
        self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                path.to_owned(),
                "branch".to_owned(),
                "--show-current".to_owned(),
            ],
        )
    }

    fn repository_matches(
        &self,
        path: &str,
        forge: Forge,
        repository: &str,
    ) -> Result<bool, String> {
        let remote = self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                path.to_owned(),
                "config".to_owned(),
                "--local".to_owned(),
                "--get".to_owned(),
                "remote.origin.url".to_owned(),
            ],
        )?;
        Ok(match forge {
            Forge::Github => github_repository(&remote) == Some(repository),
            Forge::Bitbucket => bitbucket_repository(&remote)
                .is_some_and(|found| found.eq_ignore_ascii_case(repository)),
            Forge::Gitlab => false,
        })
    }

    fn head_commit(&self, path: &str) -> Result<CommitSha, String> {
        let output = self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                path.to_owned(),
                "rev-parse".to_owned(),
                "--verify".to_owned(),
                "HEAD^{commit}".to_owned(),
            ],
        )?;
        CommitSha::parse(output.trim()).map_err(|err| format!("invalid local HEAD commit: {err}"))
    }

    fn commit_exists(&self, cwd: &Path, commit: &CommitSha) -> Result<bool, String> {
        match self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                cwd.to_string_lossy().into_owned(),
                "cat-file".to_owned(),
                "-e".to_owned(),
                format!("{commit}^{{commit}}"),
            ],
        ) {
            Ok(_) => Ok(true),
            Err(err) if err.starts_with("git execution failed:") => Err(err),
            Err(_) => Ok(false),
        }
    }

    fn is_worktree_clean(&self, path: &str) -> Result<bool, String> {
        let output = self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                path.to_owned(),
                "status".to_owned(),
                "--porcelain".to_owned(),
            ],
        )?;
        Ok(output.trim().is_empty())
    }

    fn fetch_ref(&self, cwd: &Path, refspec: &str) -> Result<CommitSha, String> {
        let cwd_str = cwd.to_string_lossy().into_owned();
        self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                cwd_str.clone(),
                "fetch".to_owned(),
                "origin".to_owned(),
                refspec.to_owned(),
            ],
        )?;
        let output = self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                cwd_str,
                "rev-parse".to_owned(),
                "--verify".to_owned(),
                "FETCH_HEAD^{commit}".to_owned(),
            ],
        )?;
        CommitSha::parse(output.trim()).map_err(|err| format!("invalid FETCH_HEAD commit: {err}"))
    }

    fn is_ancestor(&self, path: &str, ancestor: &str, descendant: &str) -> Result<bool, String> {
        match self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                path.to_owned(),
                "merge-base".to_owned(),
                "--is-ancestor".to_owned(),
                ancestor.to_owned(),
                descendant.to_owned(),
            ],
        ) {
            Ok(_) => Ok(true),
            Err(err) if err.starts_with("git execution failed:") => Err(err),
            Err(_) => Ok(false),
        }
    }

    fn merge_ff_only(&self, path: &str, target: &str) -> Result<(), String> {
        self.commands.run_text(
            "git",
            &[
                "-C".to_owned(),
                path.to_owned(),
                "merge".to_owned(),
                "--ff-only".to_owned(),
                target.to_owned(),
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
