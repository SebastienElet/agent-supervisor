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
