mod dispatch;
mod followup;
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
use crate::command::{CommandOutput, execute_command};

pub use dispatch::{GitDispatchPort, JsonGitAdapter};
pub use followup::FollowupPublicationCheck;
pub(crate) use remote::parse_forge_remote;
use remote::parse_porcelain_worktree_entries;
pub use remote::{bitbucket_repository, github_repository};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub locked: bool,
    pub prunable: bool,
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
    /// Returns a machine-readable reason if ancestry inspection fails.
    fn is_ancestor(
        &self,
        path: &Path,
        ancestor: &CommitSha,
        descendant: &CommitSha,
    ) -> Result<bool, String> {
        let _ = path;
        Ok(ancestor == descendant)
    }

    /// # Errors
    /// Returns a machine-readable reason if follow-up publication cannot be verified.
    fn verify_followup_publication(
        &self,
        _path: &Path,
        _reviewed_head: &CommitSha,
        _head: &CommitSha,
        _destination: &str,
        _merge_hash: &str,
        _pr_head_hash: Option<&str>,
    ) -> Result<FollowupPublicationCheck, String> {
        Err("followup_proof_unavailable".to_owned())
    }

    /// # Errors
    /// Returns a machine-readable reason if checking worktree cleanliness fails.
    fn is_worktree_clean(&self, path: &Path) -> Result<bool, String>;

    /// # Errors
    /// Returns a machine-readable reason if reading the local branch HEAD fails.
    fn branch_head(&self, _root: &Path, _branch: &str) -> Result<Option<CommitSha>, String> {
        Err("branch_head_unavailable".to_owned())
    }

    /// # Errors
    /// Returns a machine-readable reason if removing the linked worktree fails.
    fn remove_worktree(&self, _root: &Path, _path: &Path) -> Result<(), String> {
        Err("worktree_remove_unavailable".to_owned())
    }

    /// # Errors
    /// Returns a machine-readable reason if pruning stale worktrees fails.
    fn prune_worktrees(&self, _root: &Path) -> Result<(), String> {
        Err("worktree_prune_unavailable".to_owned())
    }

    /// # Errors
    /// Returns a machine-readable reason if deleting the local branch fails.
    fn delete_branch(&self, _root: &Path, _branch: &str) -> Result<(), String> {
        Err("branch_delete_unavailable".to_owned())
    }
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

    pub(super) fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = git_command_in(root, args);
        self.execute(&mut command)
    }

    pub(super) fn read(&self, root: &Path, args: &[&str]) -> Result<String, String> {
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
                prunable: false,
            };
            for field in fields {
                if let Some(branch) = field.strip_prefix("branch refs/heads/") {
                    worktree.branch = Some(branch.to_owned());
                }
                if field == "locked" || field.starts_with("locked ") {
                    worktree.locked = true;
                }
                if field == "prunable" || field.starts_with("prunable ") {
                    worktree.prunable = true;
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

    fn is_ancestor(
        &self,
        path: &Path,
        ancestor: &CommitSha,
        descendant: &CommitSha,
    ) -> Result<bool, String> {
        if ancestor == descendant {
            return Ok(true);
        }
        followup::is_ancestor(self, path, ancestor.as_str(), descendant.as_str())
    }

    fn verify_followup_publication(
        &self,
        path: &Path,
        reviewed_head: &CommitSha,
        head: &CommitSha,
        destination: &str,
        merge_hash: &str,
        pr_head_hash: Option<&str>,
    ) -> Result<FollowupPublicationCheck, String> {
        followup::verify_followup_publication(
            self,
            path,
            reviewed_head,
            head,
            destination,
            merge_hash,
            pr_head_hash,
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

    fn branch_head(&self, root: &Path, branch: &str) -> Result<Option<CommitSha>, String> {
        if !is_valid_local_branch_name(branch) {
            return Err("invalid_branch_name".to_owned());
        }
        let rev = format!("refs/heads/{branch}^{{commit}}");
        let result = self.git(root, &["rev-parse", "--verify", "--quiet", &rev])?;
        if result.exit_code == Some(0) {
            return CommitSha::parse(result.stdout.trim())
                .map(Some)
                .map_err(|_| "invalid_checkout_head".to_owned());
        }
        if result.exit_code == Some(1)
            && result.stdout.trim().is_empty()
            && result.stderr.is_empty()
        {
            return Ok(None);
        }
        Err("git_inspection_failed".to_owned())
    }

    fn remove_worktree(&self, root: &Path, path: &Path) -> Result<(), String> {
        let path_str = path.to_string_lossy();
        let result = self.git(root, &["worktree", "remove", path_str.as_ref()])?;
        if result.exit_code == Some(0) {
            return Ok(());
        }
        Err("worktree_remove_failed".to_owned())
    }

    fn prune_worktrees(&self, root: &Path) -> Result<(), String> {
        let result = self.git(root, &["worktree", "prune"])?;
        if result.exit_code == Some(0) {
            return Ok(());
        }
        Err("worktree_prune_failed".to_owned())
    }

    fn delete_branch(&self, root: &Path, branch: &str) -> Result<(), String> {
        if !is_valid_local_branch_name(branch) {
            return Err("invalid_branch_name".to_owned());
        }
        let result = self.git(root, &["branch", "-D", branch])?;
        if result.exit_code == Some(0) || result.stderr.contains("not found") {
            return Ok(());
        }
        Err("branch_delete_failed".to_owned())
    }
}

fn is_valid_local_branch_name(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.contains("..")
        && !branch
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

#[cfg(test)]
mod tests;
