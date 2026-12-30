use std::path::{Path, PathBuf};

use agent_supervisor_domain::{CommitSha, Forge};

use crate::command::TextCommandRunner;

use super::{
    GitWorktree,
    remote::{bitbucket_repository, github_repository, parse_porcelain_worktree_entries},
};

pub trait GitDispatchPort {
    /// # Errors
    /// Returns an error if listing worktrees fails or produces malformed output.
    fn list_worktrees(&self, cwd: &Path) -> Result<Vec<GitWorktree>, String>;

    /// # Errors
    /// Returns an error if listing worktrees fails or produces malformed output.
    fn worktree_path(&self, cwd: &Path, branch: &str) -> Result<Option<PathBuf>, String>;

    /// # Errors
    /// Returns an error if listing worktrees fails or produces malformed output.
    fn worktree_exists(&self, cwd: &Path, branch: &str) -> Result<bool, String>;

    /// # Errors
    /// Returns an error if removing or pruning the linked worktree fails.
    fn remove_worktree(&self, cwd: &Path, path: &Path) -> Result<(), String>;

    /// # Errors
    /// Returns an error if deleting the local branch fails for a reason other than absence.
    fn delete_branch(&self, cwd: &Path, branch: &str) -> Result<(), String>;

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

impl JsonGitAdapter<'_> {
    fn run_git(&self, path: &str, args: &[&str]) -> Result<String, String> {
        let mut full_args = Vec::with_capacity(args.len() + 2);
        full_args.push("-C".to_owned());
        full_args.push(path.to_owned());
        full_args.extend(args.iter().map(|arg| (*arg).to_owned()));
        self.commands.run_text("git", &full_args)
    }

    fn run_git_predicate(&self, path: &str, args: &[&str]) -> Result<bool, String> {
        match self.run_git(path, args) {
            Ok(_) => Ok(true),
            Err(err) if err.starts_with("git execution failed:") => Err(err),
            Err(_) => Ok(false),
        }
    }

    fn is_prunable_linked_worktree(&self, cwd: &Path, path: &Path) -> Result<bool, String> {
        if !path.is_absolute() {
            return Ok(false);
        }
        Ok(self
            .list_worktrees(cwd)?
            .iter()
            .skip(1)
            .any(|tree| tree.prunable && !tree.locked && paths_match(&tree.path, path)))
    }
}

fn paths_match(left: &Path, right: &Path) -> bool {
    left == right
        || matches!(
            (left.canonicalize(), right.canonicalize()),
            (Ok(l), Ok(r)) if l == r
        )
}

fn remove_leftover_worktree_path(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!(
            "failed to inspect leftover worktree '{}': {err}",
            path.display()
        )),
        Ok(meta) => {
            let result = if meta.file_type().is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            };
            result.map_err(|err| {
                format!(
                    "failed to remove leftover worktree '{}': {err}",
                    path.display()
                )
            })
        }
    }
}

impl GitDispatchPort for JsonGitAdapter<'_> {
    fn list_worktrees(&self, cwd: &Path) -> Result<Vec<GitWorktree>, String> {
        let cwd_str = cwd.to_string_lossy();
        let listing = self.run_git(&cwd_str, &["worktree", "list", "--porcelain", "-z"])?;
        if !listing.starts_with("worktree ") || !listing.ends_with("\0\0") {
            return Err("invalid Git worktree listing".to_owned());
        }
        let mut worktrees = Vec::new();
        for parsed in parse_porcelain_worktree_entries(&listing) {
            let (path, fields) = parsed.ok_or("invalid Git worktree entry")?;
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
            return Err("invalid Git worktree listing".to_owned());
        }
        Ok(worktrees)
    }

    fn worktree_path(&self, cwd: &Path, branch: &str) -> Result<Option<PathBuf>, String> {
        for tree in self.list_worktrees(cwd)? {
            let matches_branch = tree.branch.as_deref() == Some(branch)
                || (tree.path.is_dir()
                    && self
                        .current_branch(&tree.path.to_string_lossy())
                        .is_ok_and(|current| current == branch));
            if matches_branch {
                return Ok(Some(tree.path));
            }
        }
        Ok(None)
    }

    fn worktree_exists(&self, cwd: &Path, branch: &str) -> Result<bool, String> {
        Ok(self.worktree_path(cwd, branch)?.is_some())
    }

    fn remove_worktree(&self, cwd: &Path, path: &Path) -> Result<(), String> {
        let cwd_str = cwd.to_string_lossy();
        let path_str = path.to_string_lossy();
        if self.is_prunable_linked_worktree(cwd, path)? {
            remove_leftover_worktree_path(path)?;
            self.run_git(&cwd_str, &["worktree", "prune"])?;
            return Ok(());
        }
        if std::fs::symlink_metadata(path).is_ok() {
            self.run_git(&cwd_str, &["worktree", "remove", "--force", &path_str])?;
        }
        self.run_git(&cwd_str, &["worktree", "prune"])?;
        Ok(())
    }

    fn delete_branch(&self, cwd: &Path, branch: &str) -> Result<(), String> {
        if branch.is_empty()
            || branch.starts_with('-')
            || branch.contains("..")
            || branch
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
        {
            return Err(format!("invalid local branch name '{branch}'"));
        }
        let cwd_str = cwd.to_string_lossy();
        match self.run_git(&cwd_str, &["branch", "-D", branch]) {
            Ok(_) => Ok(()),
            Err(err) if err.contains("not found") => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn current_branch(&self, path: &str) -> Result<String, String> {
        self.run_git(path, &["branch", "--show-current"])
    }

    fn repository_matches(
        &self,
        path: &str,
        forge: Forge,
        repository: &str,
    ) -> Result<bool, String> {
        let remote = self.run_git(path, &["config", "--local", "--get", "remote.origin.url"])?;
        Ok(match forge {
            Forge::Github => github_repository(&remote) == Some(repository),
            Forge::Bitbucket => bitbucket_repository(&remote)
                .is_some_and(|found| found.eq_ignore_ascii_case(repository)),
            Forge::Gitlab => false,
        })
    }

    fn head_commit(&self, path: &str) -> Result<CommitSha, String> {
        let output = self.run_git(path, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        CommitSha::parse(output.trim()).map_err(|err| format!("invalid local HEAD commit: {err}"))
    }

    fn commit_exists(&self, cwd: &Path, commit: &CommitSha) -> Result<bool, String> {
        let cwd_str = cwd.to_string_lossy();
        let rev = format!("{commit}^{{commit}}");
        self.run_git_predicate(&cwd_str, &["cat-file", "-e", &rev])
    }

    fn is_worktree_clean(&self, path: &str) -> Result<bool, String> {
        let output = self.run_git(path, &["status", "--porcelain"])?;
        Ok(output.trim().is_empty())
    }

    fn fetch_ref(&self, cwd: &Path, refspec: &str) -> Result<CommitSha, String> {
        let cwd_str = cwd.to_string_lossy();
        self.run_git(&cwd_str, &["fetch", "origin", refspec])?;
        let output = self.run_git(&cwd_str, &["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
        CommitSha::parse(output.trim()).map_err(|err| format!("invalid FETCH_HEAD commit: {err}"))
    }

    fn is_ancestor(&self, path: &str, ancestor: &str, descendant: &str) -> Result<bool, String> {
        self.run_git_predicate(path, &["merge-base", "--is-ancestor", ancestor, descendant])
    }

    fn merge_ff_only(&self, path: &str, target: &str) -> Result<(), String> {
        self.run_git(path, &["merge", "--ff-only", target])?;
        Ok(())
    }
}
