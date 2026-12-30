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

#[test]
fn repository_matches_distinguishes_github_and_bitbucket_origins() -> Result<(), String> {
    for remote in [
        "git@bitbucket.org:acme-corp/service.git",
        "ssh://git@bitbucket.org/acme-corp/service.git",
        "https://bitbucket.org/acme-corp/service.git",
        "https://user@bitbucket.org/acme-corp/service.git",
        "https://user@bitbucket.org/Acme-Corp/Service/",
    ] {
        let output = Listing(remote.to_owned());
        let git = JsonGitAdapter { commands: &output };
        assert!(
            git.repository_matches("/tmp/checkout", Forge::Bitbucket, "acme-corp/service")?,
            "expected Bitbucket match for {remote}"
        );
        assert!(
            !git.repository_matches("/tmp/checkout", Forge::Github, "acme-corp/service")?,
            "expected GitHub mismatch for {remote}"
        );
    }
    for invalid in [
        "git@github.com:acme-corp/service.git",
        "https://@bitbucket.org/acme-corp/service.git",
        "https://evil-bitbucket.org/acme-corp/service.git",
        "https://bitbucket.org/acme-corp/service/extra.git",
    ] {
        let output = Listing(invalid.to_owned());
        let git = JsonGitAdapter { commands: &output };
        assert!(
            !git.repository_matches("/tmp/checkout", Forge::Bitbucket, "acme-corp/service")?,
            "expected Bitbucket rejection for {invalid}"
        );
    }
    Ok(())
}

struct SequenceRunner {
    responses: std::cell::RefCell<std::collections::VecDeque<Result<String, String>>>,
    calls: std::cell::RefCell<Vec<Vec<String>>>,
}

impl SequenceRunner {
    fn new(responses: Vec<Result<String, String>>) -> Self {
        Self {
            responses: std::cell::RefCell::new(responses.into()),
            calls: std::cell::RefCell::new(Vec::new()),
        }
    }
}

impl TextCommandRunner for SequenceRunner {
    fn run_text(&self, _program: &str, args: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(args.to_vec());
        self.responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err("unexpected call".to_owned()))
    }
}

#[test]
fn worktree_path_commit_exists_clean_fetch_ancestor_and_ff_merge_follow_git_contract()
-> Result<(), String> {
    let listing = Listing(
        "worktree /tmp/checkout\0HEAD abc\0branch refs/heads/task-long\0\0worktree /tmp/wt\0HEAD def\0branch refs/heads/task\0\0"
            .to_owned(),
    );
    let git = JsonGitAdapter { commands: &listing };
    assert_eq!(
        git.worktree_path(Path::new("/tmp/checkout"), "task")?,
        Some(PathBuf::from("/tmp/wt"))
    );
    assert_eq!(
        git.worktree_path(Path::new("/tmp/checkout"), "other")?,
        None
    );

    let sha = CommitSha::parse("a".repeat(40)).map_err(|err| err.to_string())?;
    let runner = SequenceRunner::new(vec![
        Ok(String::new()),
        Err("git rejected operation: fatal: Not a valid object name".to_owned()),
        Err("git execution failed: SpawnFailed".to_owned()),
        Ok(String::new()),
        Ok(" M src/lib.rs".to_owned()),
        Ok(String::new()),
        Ok(sha.as_str().to_owned()),
        Ok(String::new()),
        Err("git rejected operation: ".to_owned()),
        Ok(String::new()),
    ]);
    let git = JsonGitAdapter { commands: &runner };
    assert!(git.commit_exists(Path::new("/repo"), &sha)?);
    assert!(!git.commit_exists(Path::new("/repo"), &sha)?);
    assert!(git.commit_exists(Path::new("/repo"), &sha).is_err());
    assert!(git.is_worktree_clean("/wt")?);
    assert!(!git.is_worktree_clean("/wt")?);
    assert_eq!(git.fetch_ref(Path::new("/wt"), "refs/heads/task")?, sha);
    assert!(git.is_ancestor("/wt", "HEAD", "FETCH_HEAD")?);
    assert!(!git.is_ancestor("/wt", "HEAD", "FETCH_HEAD")?);
    git.merge_ff_only("/wt", "FETCH_HEAD")?;

    let calls = runner.calls.borrow();
    assert_eq!(
        calls.first().map(Vec::as_slice),
        Some(
            [
                "-C".to_owned(),
                "/repo".to_owned(),
                "cat-file".to_owned(),
                "-e".to_owned(),
                format!("{sha}^{{commit}}"),
            ]
            .as_slice()
        )
    );
    assert_eq!(
        calls.get(5).map(Vec::as_slice),
        Some(
            [
                "-C".to_owned(),
                "/wt".to_owned(),
                "fetch".to_owned(),
                "origin".to_owned(),
                "refs/heads/task".to_owned(),
            ]
            .as_slice()
        )
    );
    assert_eq!(
        calls.get(6).map(Vec::as_slice),
        Some(
            [
                "-C".to_owned(),
                "/wt".to_owned(),
                "rev-parse".to_owned(),
                "--verify".to_owned(),
                "FETCH_HEAD^{commit}".to_owned(),
            ]
            .as_slice()
        )
    );
    assert_eq!(
        calls.get(9).map(Vec::as_slice),
        Some(
            [
                "-C".to_owned(),
                "/wt".to_owned(),
                "merge".to_owned(),
                "--ff-only".to_owned(),
                "FETCH_HEAD".to_owned(),
            ]
            .as_slice()
        )
    );
    Ok(())
}

#[test]
fn list_worktrees_parses_prunable_and_locked_flags() -> Result<(), String> {
    let listing = Listing(
        "worktree /tmp/repo\0HEAD aaa\0branch refs/heads/main\0\0\
         worktree /tmp/wt-prunable-reason\0HEAD bbb\0branch refs/heads/task-1\0prunable gitdir file points to non-existent location\0\0\
         worktree /tmp/wt-prunable-bare\0HEAD ccc\0branch refs/heads/task-2\0prunable\0\0\
         worktree /tmp/wt-locked\0HEAD ddd\0branch refs/heads/task-3\0locked\0\0"
            .to_owned(),
    );
    let git = JsonGitAdapter { commands: &listing };
    let trees = git.list_worktrees(Path::new("/tmp/repo"))?;
    let [primary, prunable_reason, prunable_bare, locked] = trees.as_slice() else {
        return Err(format!("expected 4 worktrees, got {}", trees.len()));
    };
    assert!(!primary.prunable && !primary.locked);
    assert!(prunable_reason.prunable && !prunable_reason.locked);
    assert!(prunable_bare.prunable && !prunable_bare.locked);
    assert!(!locked.prunable && locked.locked);
    Ok(())
}

#[test]
fn remove_worktree_prunes_and_deletes_leftover_dir_only_when_linked_worktree_is_prunable()
-> Result<(), String> {
    let base = std::env::temp_dir().join(format!(
        "agent-supervisor-git-prunable-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    let prunable_dir = base.join("wt-prunable");
    let prune_fail_dir = base.join("wt-prune-fail");
    let locked_dir = base.join("wt-locked");
    let missing_dir = base.join("wt-missing");
    std::fs::create_dir_all(&repo).map_err(|err| err.to_string())?;
    std::fs::create_dir_all(&prunable_dir).map_err(|err| err.to_string())?;
    std::fs::write(prunable_dir.join("leftover.txt"), "stale").map_err(|err| err.to_string())?;
    std::fs::create_dir_all(&prune_fail_dir).map_err(|err| err.to_string())?;
    std::fs::write(prune_fail_dir.join("keep.txt"), "keep").map_err(|err| err.to_string())?;
    std::fs::create_dir_all(&locked_dir).map_err(|err| err.to_string())?;
    std::fs::write(locked_dir.join("locked.txt"), "locked").map_err(|err| err.to_string())?;

    let listing = format!(
        "worktree {}\0HEAD aaa\0branch refs/heads/main\0prunable\0\0\
         worktree {}\0HEAD bbb\0branch refs/heads/t1\0prunable gitdir file points to non-existent location\0\0\
         worktree {}\0HEAD ccc\0branch refs/heads/t2\0prunable\0\0\
         worktree {}\0HEAD ddd\0branch refs/heads/t3\0locked\0\0\
         worktree {}\0HEAD eee\0branch refs/heads/t4\0prunable\0\0",
        repo.display(),
        prunable_dir.display(),
        prune_fail_dir.display(),
        locked_dir.display(),
        missing_dir.display(),
    );

    let runner = SequenceRunner::new(vec![
        Ok(listing.clone()),
        Ok(String::new()),
        Ok(listing.clone()),
        Err("git rejected operation: prune failed".to_owned()),
        Ok(listing.clone()),
        Ok(String::new()),
        Ok(listing.clone()),
        Err("git rejected operation: cannot remove a locked working tree".to_owned()),
        Ok(listing),
        Err("git rejected operation: cannot remove primary worktree".to_owned()),
    ]);
    let git = JsonGitAdapter { commands: &runner };

    git.remove_worktree(&repo, &prunable_dir)?;
    assert!(!prunable_dir.exists());

    let prune_err = git.remove_worktree(&repo, &prune_fail_dir);
    assert!(prune_err.is_err());
    assert!(prune_fail_dir.join("keep.txt").exists());

    git.remove_worktree(&repo, &missing_dir)?;

    let locked_err = git.remove_worktree(&repo, &locked_dir);
    assert!(locked_err.is_err());
    assert!(locked_dir.join("locked.txt").exists());

    let primary_err = git.remove_worktree(&repo, &repo);
    assert!(primary_err.is_err());
    assert!(repo.is_dir());

    let calls = runner.calls.borrow();
    assert_eq!(
        calls.get(1).map(Vec::as_slice),
        Some(
            [
                "-C".to_owned(),
                repo.display().to_string(),
                "worktree".to_owned(),
                "prune".to_owned(),
            ]
            .as_slice()
        )
    );
    assert!(
        calls
            .get(7)
            .is_some_and(|args| args.iter().any(|arg| arg == "remove"))
    );
    assert!(
        calls
            .get(9)
            .is_some_and(|args| args.iter().any(|arg| arg == "remove"))
    );

    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}
