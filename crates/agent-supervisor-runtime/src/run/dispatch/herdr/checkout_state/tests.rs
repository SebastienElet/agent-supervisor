use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{CommitSha, Forge, PartialErrorScope};
use agent_supervisor_process::git::GitDispatchPort;

use super::{
    MISSING_CHECKOUT_CODE, WorkspaceCheckoutInspection, WorkspaceCheckoutState,
    inspect_workspace_checkout, missing_checkout_partial_error, workspace_checkout_state,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct StubGit {
    branch: Result<String, String>,
    repo_match: Result<bool, String>,
}

impl GitDispatchPort for StubGit {
    fn list_worktrees(
        &self,
        _cwd: &Path,
    ) -> Result<Vec<agent_supervisor_process::git::GitWorktree>, String> {
        Ok(Vec::new())
    }

    fn worktree_path(&self, _cwd: &Path, _branch: &str) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }

    fn worktree_exists(&self, _cwd: &Path, _branch: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn remove_worktree(&self, _cwd: &Path, _path: &Path) -> Result<(), String> {
        Ok(())
    }

    fn delete_branch(&self, _cwd: &Path, _branch: &str) -> Result<(), String> {
        Ok(())
    }

    fn current_branch(&self, _path: &str) -> Result<String, String> {
        self.branch.clone()
    }

    fn repository_matches(
        &self,
        _path: &str,
        _forge: Forge,
        _repository: &str,
    ) -> Result<bool, String> {
        self.repo_match.clone()
    }

    fn head_commit(&self, _path: &str) -> Result<CommitSha, String> {
        Err("unused".to_owned())
    }

    fn commit_exists(&self, _cwd: &Path, _commit: &CommitSha) -> Result<bool, String> {
        Ok(false)
    }

    fn is_worktree_clean(&self, _path: &str) -> Result<bool, String> {
        Ok(true)
    }

    fn fetch_ref(&self, _cwd: &Path, _refspec: &str) -> Result<CommitSha, String> {
        Err("unused".to_owned())
    }

    fn is_ancestor(&self, _path: &str, _ancestor: &str, _descendant: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn merge_ff_only(&self, _path: &str, _target: &str) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn checkout_state_distinguishes_missing_existing_symlink_and_relative_paths()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new("checkout-state-unit")?;
    let missing = temp.path().join("removed-worktree");
    assert_eq!(
        workspace_checkout_state(&missing.to_string_lossy()),
        WorkspaceCheckoutState::Missing
    );

    let existing_dir = temp.path().join("existing");
    fs::create_dir_all(&existing_dir)?;
    assert_eq!(
        workspace_checkout_state(&existing_dir.to_string_lossy()),
        WorkspaceCheckoutState::Existing
    );

    let regular_file = temp.path().join("file");
    fs::write(&regular_file, "content")?;
    assert_eq!(
        workspace_checkout_state(&regular_file.to_string_lossy()),
        WorkspaceCheckoutState::Existing
    );

    #[cfg(unix)]
    {
        let dangling = temp.path().join("dangling");
        std::os::unix::fs::symlink(&missing, &dangling)?;
        assert_eq!(
            workspace_checkout_state(&dangling.to_string_lossy()),
            WorkspaceCheckoutState::Existing
        );
    }

    assert_eq!(
        workspace_checkout_state("relative/path"),
        WorkspaceCheckoutState::Inaccessible
    );
    assert_eq!(
        workspace_checkout_state(""),
        WorkspaceCheckoutState::Inaccessible
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn checkout_state_treats_permission_denied_parent_as_inaccessible()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new("checkout-state-perm")?;
    let locked_parent = temp.path().join("locked");
    let child = locked_parent.join("worktree");
    fs::create_dir_all(&child)?;
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o000))?;
    let probe = fs::symlink_metadata(&child);
    let state = workspace_checkout_state(&child.to_string_lossy());
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o755))?;
    if matches!(probe, Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied) {
        assert_eq!(state, WorkspaceCheckoutState::Inaccessible);
    }
    Ok(())
}

#[test]
fn inspect_workspace_checkout_preserves_git_errors_on_existing_dirs_and_handles_missing_race()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new("inspect-checkout-unit")?;
    let missing = temp.path().join("deleted-wt");
    let missing_str = missing.to_string_lossy().into_owned();
    let existing = temp.path().join("existing-wt");
    fs::create_dir_all(&existing)?;
    let existing_str = existing.to_string_lossy().into_owned();

    let missing_branch_git = StubGit {
        branch: Err("fatal: cannot change to deleted dir: No such file or directory".to_owned()),
        repo_match: Ok(true),
    };
    assert_eq!(
        inspect_workspace_checkout(
            &missing_branch_git,
            &missing_str,
            Forge::Github,
            "acme/app",
            |b| b == "issue-1"
        ),
        WorkspaceCheckoutInspection::Missing {
            path: missing_str.clone()
        }
    );
    assert_eq!(
        inspect_workspace_checkout(
            &missing_branch_git,
            &existing_str,
            Forge::Github,
            "acme/app",
            |b| b == "issue-1"
        ),
        WorkspaceCheckoutInspection::Error {
            path: existing_str.clone(),
            detail: "fatal: cannot change to deleted dir: No such file or directory".to_owned(),
        }
    );

    let race_repo_git = StubGit {
        branch: Ok("issue-1".to_owned()),
        repo_match: Err(
            "fatal: cannot change to deleted dir: No such file or directory".to_owned(),
        ),
    };
    assert_eq!(
        inspect_workspace_checkout(
            &race_repo_git,
            &missing_str,
            Forge::Github,
            "acme/app",
            |b| b == "issue-1"
        ),
        WorkspaceCheckoutInspection::Missing { path: missing_str }
    );
    assert_eq!(
        inspect_workspace_checkout(
            &race_repo_git,
            &existing_str,
            Forge::Github,
            "acme/app",
            |b| b == "issue-1"
        ),
        WorkspaceCheckoutInspection::Error {
            path: existing_str,
            detail: "fatal: cannot change to deleted dir: No such file or directory".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn missing_checkout_partial_error_handles_valid_and_invalid_workspace_ids()
-> Result<(), Box<dyn std::error::Error>> {
    let valid = missing_checkout_partial_error(Some("w-stale"), "/tmp/deleted\nwt")?;
    assert_eq!(
        valid.scope(),
        &PartialErrorScope::HerdrWorkspace {
            workspace_id: agent_supervisor_domain::HerdrId::parse("w-stale")?
        }
    );
    assert_eq!(
        valid.code().map(agent_supervisor_domain::ErrorCode::as_str),
        Some(MISSING_CHECKOUT_CODE)
    );
    assert!(valid.message().as_str().contains("w-stale"));
    assert!(valid.message().as_str().contains("\\n"));

    let invalid = missing_checkout_partial_error(None, "/tmp/deleted-wt")?;
    assert_eq!(invalid.scope(), &PartialErrorScope::Adapter);
    assert_eq!(
        invalid
            .code()
            .map(agent_supervisor_domain::ErrorCode::as_str),
        Some(MISSING_CHECKOUT_CODE)
    );
    Ok(())
}
