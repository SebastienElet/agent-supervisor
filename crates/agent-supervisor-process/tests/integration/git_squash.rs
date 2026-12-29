use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_domain::CommitSha;
use agent_supervisor_process::git::{GitRepositoryPort, SquashVerification, SystemGitAdapter};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> TestResult<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-{label}-{}-{id}",
            std::process::id()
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

fn git(cwd: &Path, args: &[&str]) -> TestResult<String> {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    let output = cmd
        .arg("-C")
        .arg(cwd)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn rev_parse(cwd: &Path, rev: &str) -> TestResult<CommitSha> {
    Ok(CommitSha::parse(git(cwd, &["rev-parse", rev])?.trim())?)
}

struct SquashFixture {
    root: TempDir,
    remote: PathBuf,
    primary: PathBuf,
    worktree: PathBuf,
}

impl SquashFixture {
    fn new(label: &str) -> TestResult<Self> {
        let root = TempDir::new(label)?;
        let remote = root.path().join("remote.git");
        let primary = root.path().join("primary");
        let worktree = root.path().join("worktree");
        fs::create_dir(&remote)?;
        git(&remote, &["init", "--bare", "--initial-branch=develop"])?;
        git(
            root.path(),
            &[
                "clone",
                remote.to_str().ok_or("remote path")?,
                primary.to_str().ok_or("primary path")?,
            ],
        )?;
        git(&primary, &["checkout", "-B", "develop"])?;
        fs::write(primary.join("kept.txt"), "base\n")?;
        fs::write(primary.join("obsolete.txt"), "remove me\n")?;
        fs::write(primary.join("shared.txt"), "original\n")?;
        git(&primary, &["add", "."])?;
        git(&primary, &["commit", "-m", "chore: initial base"])?;
        git(&primary, &["push", "-u", "origin", "develop"])?;
        git(
            &primary,
            &[
                "worktree",
                "add",
                "-b",
                "DEMO-1-feature",
                worktree.to_str().ok_or("worktree path")?,
                "origin/develop",
            ],
        )?;
        Ok(Self {
            root,
            remote,
            primary,
            worktree,
        })
    }

    fn squash_feature_into_develop(&self, extra_integration_after: bool) -> TestResult<CommitSha> {
        let integrator = self.root.path().join("integrator");
        if !integrator.exists() {
            git(
                self.root.path(),
                &[
                    "clone",
                    self.remote.to_str().ok_or("remote path")?,
                    integrator.to_str().ok_or("integrator path")?,
                ],
            )?;
        }
        git(&integrator, &["fetch", "origin", "--prune"])?;
        git(
            &integrator,
            &["checkout", "-B", "develop", "origin/develop"],
        )?;

        fs::write(integrator.join("other-before.txt"), "other PR before\n")?;
        git(&integrator, &["add", "other-before.txt"])?;
        git(&integrator, &["commit", "-m", "feat: other work before"])?;

        git(&integrator, &["merge", "--squash", "origin/DEMO-1-feature"])?;
        git(&integrator, &["commit", "-m", "feat: squash DEMO-1 (#42)"])?;
        let merge_sha = rev_parse(&integrator, "HEAD")?;

        if extra_integration_after {
            fs::write(integrator.join("other-after.txt"), "other PR after\n")?;
            git(&integrator, &["add", "other-after.txt"])?;
            git(&integrator, &["commit", "-m", "feat: other work after"])?;
        }
        git(&integrator, &["push", "origin", "develop"])?;
        git(
            &integrator,
            &["push", "origin", "--delete", "DEMO-1-feature"],
        )?;
        git(&self.primary, &["fetch", "origin", "--prune"])?;
        Ok(merge_sha)
    }
}

#[test]
fn verifies_squash_with_deleted_source_branch_additional_commits_and_rewritten_local_sha()
-> TestResult {
    let fixture = SquashFixture::new("squash-verified")?;
    let adapter = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };

    fs::write(fixture.worktree.join("kept.txt"), "updated\n")?;
    fs::write(fixture.worktree.join("added.txt"), "new file\n")?;
    fs::write(fixture.worktree.join("space [1].txt"), "literal pathspec\n")?;
    fs::remove_file(fixture.worktree.join("obsolete.txt"))?;
    crate::support::write_executable(&fixture.worktree.join("run.sh"), "#!/bin/sh\necho ok\n")?;
    git(&fixture.worktree, &["add", "-A"])?;
    git(
        &fixture.worktree,
        &["commit", "-m", "feat: implement DEMO-1"],
    )?;
    git(
        &fixture.worktree,
        &["push", "-u", "origin", "DEMO-1-feature"],
    )?;

    let merge_sha = fixture.squash_feature_into_develop(true)?;

    git(
        &fixture.worktree,
        &[
            "commit",
            "--amend",
            "-m",
            "feat: implement DEMO-1 (amended)",
        ],
    )?;
    let local_head = adapter.head(&fixture.worktree)?;
    assert!(!adapter.remote_contains(&fixture.worktree, &local_head)?);
    assert_eq!(
        adapter.verify_squash_merge(&fixture.worktree, &local_head, &merge_sha, "develop")?,
        SquashVerification::Verified
    );

    git(&fixture.worktree, &["update-index", "--chmod=-x", "run.sh"])?;
    git(&fixture.worktree, &["commit", "-m", "chore: drop exec bit"])?;
    let mode_head = adapter.head(&fixture.worktree)?;
    assert_eq!(
        adapter.verify_squash_merge(&fixture.worktree, &mode_head, &merge_sha, "develop")?,
        SquashVerification::DifferingLocalPath
    );
    Ok(())
}

#[test]
fn rejects_unpublished_change_partial_revert_empty_commit_wrong_destination_and_merge_commit()
-> TestResult {
    let fixture = SquashFixture::new("squash-rejects")?;
    let adapter = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };

    fs::write(fixture.worktree.join("kept.txt"), "updated\n")?;
    fs::write(fixture.worktree.join("shared.txt"), "changed too\n")?;
    git(&fixture.worktree, &["add", "-A"])?;
    git(
        &fixture.worktree,
        &["commit", "-m", "feat: implement DEMO-1"],
    )?;
    git(
        &fixture.worktree,
        &["push", "-u", "origin", "DEMO-1-feature"],
    )?;
    let merge_sha = fixture.squash_feature_into_develop(true)?;
    let matching_head = adapter.head(&fixture.worktree)?;

    assert_eq!(
        adapter.verify_squash_merge(&fixture.worktree, &matching_head, &merge_sha, "main")?,
        SquashVerification::MergeCommitNotOnDestination
    );
    assert_eq!(
        adapter.verify_squash_merge(&fixture.worktree, &matching_head, &merge_sha, "--bad")?,
        SquashVerification::MergeCommitNotOnDestination
    );
    let unknown_sha = CommitSha::parse("f".repeat(40))?;
    assert_eq!(
        adapter.verify_squash_merge(&fixture.worktree, &matching_head, &unknown_sha, "develop")?,
        SquashVerification::MergeCommitNotOnDestination
    );

    fs::write(fixture.worktree.join("shared.txt"), "original\n")?;
    git(&fixture.worktree, &["add", "shared.txt"])?;
    git(
        &fixture.worktree,
        &["commit", "-m", "revert shared locally"],
    )?;
    let partial_revert_head = adapter.head(&fixture.worktree)?;
    assert_eq!(
        adapter.verify_squash_merge(
            &fixture.worktree,
            &partial_revert_head,
            &merge_sha,
            "develop",
        )?,
        SquashVerification::DifferingLocalPath
    );

    fs::write(fixture.worktree.join("kept.txt"), "base\n")?;
    git(&fixture.worktree, &["add", "kept.txt"])?;
    git(&fixture.worktree, &["commit", "-m", "revert kept locally"])?;
    let full_revert_head = adapter.head(&fixture.worktree)?;
    assert_eq!(
        adapter.verify_squash_merge(&fixture.worktree, &full_revert_head, &merge_sha, "develop",)?,
        SquashVerification::DifferingLocalPath
    );

    git(
        &fixture.worktree,
        &["reset", "--hard", matching_head.as_str()],
    )?;
    fs::write(fixture.worktree.join("extra.txt"), "unpushed\n")?;
    git(&fixture.worktree, &["add", "extra.txt"])?;
    git(&fixture.worktree, &["commit", "-m", "wip: unpushed"])?;
    let extra_head = adapter.head(&fixture.worktree)?;
    assert_eq!(
        adapter.verify_squash_merge(&fixture.worktree, &extra_head, &merge_sha, "develop")?,
        SquashVerification::DifferingLocalPath
    );

    git(
        &fixture.primary,
        &["checkout", "-B", "develop", "origin/develop"],
    )?;
    git(
        &fixture.primary,
        &["checkout", "-b", "side-branch", "HEAD~2"],
    )?;
    fs::write(fixture.primary.join("side.txt"), "side\n")?;
    git(&fixture.primary, &["add", "side.txt"])?;
    git(&fixture.primary, &["commit", "-m", "feat: side"])?;
    git(&fixture.primary, &["checkout", "develop"])?;
    git(
        &fixture.primary,
        &["merge", "--no-ff", "side-branch", "-m", "merge side"],
    )?;
    git(&fixture.primary, &["push", "origin", "develop"])?;
    git(&fixture.primary, &["fetch", "origin"])?;
    let two_parent_merge = rev_parse(&fixture.primary, "origin/develop")?;
    assert_eq!(
        adapter.verify_squash_merge(
            &fixture.worktree,
            &matching_head,
            &two_parent_merge,
            "develop",
        )?,
        SquashVerification::MergeHistoryAmbiguous
    );
    Ok(())
}
