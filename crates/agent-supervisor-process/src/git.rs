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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SquashMergeEvidence<'a> {
    pub destination: &'a str,
    pub merge_hash: &'a str,
    pub source_head: &'a CommitSha,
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
    /// Returns a machine-readable reason if the local changes cannot be proven in the squash.
    fn verify_squash_publication(
        &self,
        _path: &Path,
        _head: &CommitSha,
        _evidence: SquashMergeEvidence<'_>,
    ) -> Result<(), String> {
        Err("squash_proof_unavailable".to_owned())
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

    fn is_local_ancestor(
        &self,
        path: &Path,
        ancestor: &CommitSha,
        descendant: &CommitSha,
    ) -> Result<bool, String> {
        let resolved = self.git(
            path,
            &[
                "--no-replace-objects",
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{descendant}^{{commit}}"),
            ],
        )?;
        if resolved.exit_code != Some(0)
            || !resolved.stderr.is_empty()
            || CommitSha::parse(resolved.stdout.trim()).ok().as_ref() != Some(descendant)
        {
            return Ok(false);
        }
        let check = self.git(
            path,
            &[
                "--no-replace-objects",
                "merge-base",
                "--is-ancestor",
                ancestor.as_str(),
                descendant.as_str(),
            ],
        )?;
        match (check.exit_code, check.stderr.is_empty()) {
            (Some(0), true) => Ok(true),
            (Some(1), true) => Ok(false),
            _ => Err("squash_comparison_failed".to_owned()),
        }
    }

    fn verify_squash_paths(
        &self,
        path: &Path,
        head: &CommitSha,
        parent: &str,
        merge: &CommitSha,
    ) -> Result<(), String> {
        let bases = self.read(
            path,
            &[
                "--no-replace-objects",
                "merge-base",
                "--all",
                head.as_str(),
                parent,
            ],
        )?;
        let base = CommitSha::parse(bases.trim()).map_err(|_| "squash_base_unverified")?;
        let paths = self.read(
            path,
            &[
                "--no-replace-objects",
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--ignore-submodules=none",
                base.as_str(),
                head.as_str(),
                "--",
            ],
        )?;
        if paths.is_empty() || !paths.ends_with('\0') {
            return Err("squash_local_delta_unverified".to_owned());
        }
        let mut args = vec![
            "--no-replace-objects",
            "--literal-pathspecs",
            "diff",
            "--quiet",
            "--no-ext-diff",
            "--ignore-submodules=none",
            head.as_str(),
            merge.as_str(),
            "--",
        ];
        args.extend(paths.split_terminator('\0'));
        let comparison = self.git(path, &args)?;
        match (comparison.exit_code, comparison.stderr.is_empty()) {
            (Some(0), true) => Ok(()),
            (Some(1), true) => Err("squash_local_changes_unpublished".to_owned()),
            _ => Err("squash_comparison_failed".to_owned()),
        }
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

    fn verify_squash_publication(
        &self,
        path: &Path,
        head: &CommitSha,
        evidence: SquashMergeEvidence<'_>,
    ) -> Result<(), String> {
        let merge_hash = evidence.merge_hash;
        if !CommitSha::is_abbreviated(merge_hash) && CommitSha::parse(merge_hash).is_err() {
            return Err("squash_commit_unavailable".to_owned());
        }
        let merge = self
            .read(
                path,
                &[
                    "--no-replace-objects",
                    "rev-parse",
                    "--verify",
                    &format!("{merge_hash}^{{commit}}"),
                ],
            )
            .map_err(|_| "squash_commit_unavailable")?;
        let merge = CommitSha::parse(merge.trim()).map_err(|_| "squash_commit_unavailable")?;
        if !merge.as_str().starts_with(merge_hash) {
            return Err("squash_commit_unavailable".to_owned());
        }
        let destination = format!("refs/remotes/origin/{}", evidence.destination);
        let destination_head = self
            .read(path, &["show-ref", "--hash", "--verify", &destination])
            .map_err(|_| "squash_destination_unverified")?;
        let destination_head = CommitSha::parse(destination_head.trim())
            .map_err(|_| "squash_destination_unverified")?;
        let ancestor = self.git(
            path,
            &[
                "--no-replace-objects",
                "merge-base",
                "--is-ancestor",
                merge.as_str(),
                destination_head.as_str(),
            ],
        )?;
        if ancestor.exit_code != Some(0) || !ancestor.stderr.is_empty() {
            return Err("squash_not_on_destination".to_owned());
        }
        let parents = self.read(
            path,
            &[
                "--no-replace-objects",
                "rev-list",
                "--parents",
                "-n",
                "1",
                merge.as_str(),
            ],
        )?;
        let fields: Vec<_> = parents.split_whitespace().collect();
        let [_, parent] = fields.as_slice() else {
            return Err("squash_parent_unverified".to_owned());
        };
        if self.is_local_ancestor(path, head, evidence.source_head)? {
            return Ok(());
        }
        self.verify_squash_paths(path, head, parent, &merge)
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
}

#[cfg(test)]
mod tests;
