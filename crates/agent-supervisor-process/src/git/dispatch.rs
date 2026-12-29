use std::path::{Path, PathBuf};

use agent_supervisor_domain::{CommitSha, Forge};

use crate::command::TextCommandRunner;

use super::remote::{bitbucket_repository, github_repository, parse_porcelain_worktree_entries};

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
}

impl GitDispatchPort for JsonGitAdapter<'_> {
    fn worktree_path(&self, cwd: &Path, branch: &str) -> Result<Option<PathBuf>, String> {
        let cwd_str = cwd.to_string_lossy();
        let listing = self.run_git(&cwd_str, &["worktree", "list", "--porcelain", "-z"])?;
        if !listing.starts_with("worktree ") || !listing.ends_with("\0\0") {
            return Err("invalid Git worktree listing".to_owned());
        }
        let expected = format!("branch refs/heads/{branch}");
        for parsed in parse_porcelain_worktree_entries(&listing) {
            let (path, mut fields) = parsed.ok_or("invalid Git worktree entry")?;
            let matches_branch = fields.any(|field| field == expected)
                || (Path::new(path).is_dir()
                    && self
                        .current_branch(path)
                        .is_ok_and(|current| current == branch));
            if matches_branch {
                return Ok(Some(PathBuf::from(path)));
            }
        }
        Ok(None)
    }

    fn worktree_exists(&self, cwd: &Path, branch: &str) -> Result<bool, String> {
        Ok(self.worktree_path(cwd, branch)?.is_some())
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
