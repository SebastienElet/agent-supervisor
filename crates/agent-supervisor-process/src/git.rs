use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_domain::CommitSha;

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

pub trait GitRepositoryPort {
    /// # Errors
    /// Returns a machine-readable reason if Git inspection fails.
    fn origin_url(&self, root: &Path) -> Result<String, String>;

    /// # Errors
    /// Returns a machine-readable reason if worktree discovery fails.
    fn worktrees(&self, root: &Path) -> Result<Vec<GitWorktree>, String>;

    /// # Errors
    /// Returns a machine-readable reason if fetching `origin/main` fails.
    fn fetch_origin_main(&self, root: &Path) -> Result<(), String>;

    /// # Errors
    /// Returns a machine-readable reason if resolving `refs/remotes/origin/main` fails.
    fn origin_main_commit(&self, root: &Path) -> Result<String, String>;

    /// # Errors
    /// Returns a machine-readable reason if checking ancestry fails.
    fn is_ancestor(&self, root: &Path, commit: &str, target: &str) -> Result<bool, String>;

    /// # Errors
    /// Returns a machine-readable reason if reading the local branch ref fails.
    fn branch_tip(&self, root: &Path, branch: &str) -> Result<Option<String>, String>;

    /// # Errors
    /// Returns a machine-readable reason if comparing branch content to `target` fails.
    fn branch_matches_target(&self, root: &Path, tip: &str, target: &str) -> Result<bool, String>;

    /// # Errors
    /// Returns a machine-readable reason if resolving `--git-common-dir` fails.
    fn git_common_dir(&self, path: &Path) -> Result<String, String>;

    /// # Errors
    /// Returns a machine-readable reason if checking worktree cleanliness fails.
    fn is_worktree_clean(&self, path: &Path) -> Result<bool, String>;

    /// # Errors
    /// Returns a machine-readable reason if deleting the local branch fails.
    fn delete_local_branch(&self, root: &Path, branch: &str) -> Result<(), String>;

    /// # Errors
    /// Returns a machine-readable reason if inspecting the remote branch ref fails.
    fn remote_branch_ls(&self, root: &Path, branch: &str) -> Result<String, String>;

    /// # Errors
    /// Returns a machine-readable reason if deleting the remote branch fails.
    fn delete_remote_branch(
        &self,
        root: &Path,
        remote: &str,
        branch: &str,
        expected_head: &str,
    ) -> Result<(), String>;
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

    fn write(&self, root: &Path, args: &[&str]) -> Result<(), String> {
        if self.git(root, args)?.exit_code != Some(0) {
            return Err("git_mutation_failed".to_owned());
        }
        Ok(())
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

    fn fetch_origin_main(&self, root: &Path) -> Result<(), String> {
        self.write(
            root,
            &[
                "fetch",
                "--no-tags",
                "origin",
                "+refs/heads/main:refs/remotes/origin/main",
            ],
        )
    }

    fn origin_main_commit(&self, root: &Path) -> Result<String, String> {
        self.read(
            root,
            &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
        )
        .map(|commit| commit.trim().to_owned())
    }

    fn is_ancestor(&self, root: &Path, commit: &str, target: &str) -> Result<bool, String> {
        let result = self.git(root, &["merge-base", "--is-ancestor", commit, target])?;
        match result.exit_code {
            Some(0) => Ok(true),
            Some(1) if result.stderr.is_empty() => Ok(false),
            _ => Err("git_ancestry_failed".to_owned()),
        }
    }

    fn branch_tip(&self, root: &Path, branch: &str) -> Result<Option<String>, String> {
        let reference = format!("refs/heads/{branch}");
        let output = self.read(
            root,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                &reference,
            ],
        )?;
        Ok(output.lines().find_map(|line| {
            line.strip_prefix(&format!("{reference} "))
                .map(str::to_owned)
        }))
    }

    fn branch_matches_target(&self, root: &Path, tip: &str, target: &str) -> Result<bool, String> {
        if self.is_ancestor(root, tip, target)? {
            return Ok(true);
        }
        let base = self.read(root, &["merge-base", target, tip])?;
        let base = base.trim();
        let changed = self.read(
            root,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                base,
                tip,
                "--",
            ],
        )?;
        for path in changed.split('\0').filter(|path| !path.is_empty()) {
            let result = self.git(
                root,
                &[
                    "--literal-pathspecs",
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--quiet",
                    tip,
                    target,
                    "--",
                    path,
                ],
            )?;
            match result.exit_code {
                Some(0) => {}
                Some(1) if result.stderr.is_empty() => return Ok(false),
                _ => return Err("git_diff_failed".to_owned()),
            }
        }
        Ok(true)
    }

    fn git_common_dir(&self, path: &Path) -> Result<String, String> {
        self.read(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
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

    fn delete_local_branch(&self, root: &Path, branch: &str) -> Result<(), String> {
        self.write(root, &["branch", "-D", "--", branch])
    }

    fn remote_branch_ls(&self, root: &Path, branch: &str) -> Result<String, String> {
        let reference = format!("refs/heads/{branch}");
        self.read(root, &["ls-remote", "--heads", "origin", &reference])
    }

    fn delete_remote_branch(
        &self,
        root: &Path,
        remote: &str,
        branch: &str,
        expected_head: &str,
    ) -> Result<(), String> {
        let reference = format!("refs/heads/{branch}");
        self.write(
            root,
            &[
                "push",
                &format!("--force-with-lease={reference}:{expected_head}"),
                remote,
                &format!(":{reference}"),
            ],
        )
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
    fn worktree_exists(&self, cwd: &Path, branch: &str) -> Result<bool, String>;

    /// # Errors
    /// Returns an error if reading the current branch fails.
    fn current_branch(&self, path: &str) -> Result<String, String>;

    /// # Errors
    /// Returns an error if reading `remote.origin.url` fails.
    fn repository_matches(&self, path: &str, repository: &str) -> Result<bool, String>;

    /// # Errors
    /// Returns an error if reading or validating the local `HEAD` commit fails.
    fn head_commit(&self, path: &str) -> Result<CommitSha, String>;
}

pub struct JsonGitAdapter<'a> {
    pub commands: &'a dyn TextCommandRunner,
}

impl GitDispatchPort for JsonGitAdapter<'_> {
    fn worktree_exists(&self, cwd: &Path, branch: &str) -> Result<bool, String> {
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
        Ok(listing.split('\0').any(|field| field == expected))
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

    fn repository_matches(&self, path: &str, repository: &str) -> Result<bool, String> {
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
        Ok(github_repository(&remote) == Some(repository))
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
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Listing(String);

    impl TextCommandRunner for Listing {
        fn run_text(&self, _: &str, _: &[String]) -> Result<String, String> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn worktree_detection_matches_exact_branch_fields() -> Result<(), String> {
        let listing = Listing(
            "worktree /tmp/checkout\0HEAD abc\0branch refs/heads/task-long\0\0worktree /tmp/line\nbreak\0HEAD def\0branch refs/heads/task\0\0worktree /tmp/detached\0HEAD abc\0detached\0\0"
                .to_owned(),
        );
        let git = JsonGitAdapter { commands: &listing };
        let cwd = Path::new("/tmp/checkout");
        assert!(git.worktree_exists(cwd, "task")?);
        assert!(git.worktree_exists(cwd, "task-long")?);
        assert!(!git.worktree_exists(cwd, "tas")?);
        assert!(!git.worktree_exists(cwd, "detached")?);
        for invalid in ["", "worktree /tmp/checkout"] {
            let listing = Listing(invalid.to_owned());
            assert!(
                JsonGitAdapter { commands: &listing }
                    .worktree_exists(cwd, "task")
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn head_commit_accepts_full_lowercase_sha_and_rejects_invalid_output() -> Result<(), String> {
        let sha1 = "a".repeat(40);
        let sha256 = "f".repeat(64);
        for valid in [sha1.clone(), format!("{sha1}\n"), sha256] {
            let output = Listing(valid.clone());
            let parsed = JsonGitAdapter { commands: &output }.head_commit("/tmp/checkout")?;
            assert_eq!(parsed.as_str(), valid.trim());
        }
        for invalid in ["", "abc1234", &"A".repeat(40), &format!("{sha1}\n{sha1}")] {
            let output = Listing(invalid.to_owned());
            assert!(
                JsonGitAdapter { commands: &output }
                    .head_commit("/tmp/checkout")
                    .is_err()
            );
        }
        Ok(())
    }
}
