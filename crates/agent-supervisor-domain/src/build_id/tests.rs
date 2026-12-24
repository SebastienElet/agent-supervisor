use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use super::{
    CLI_VERSION, PACKAGE_VERSION, UNKNOWN_BUILD_ID, build_id_label, git_head::resolve_build_id,
    is_valid_build_id, normalize_build_id,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-build-id-{label}-{}-{seq}",
            std::process::id()
        ));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn validates_safe_local_build_ids_and_rejects_paths_secrets_and_unknown_sentinel() {
    for valid in [
        "e077986",
        "2cda28819f5a",
        "e077986-dirty",
        "local_build.1",
        "0123456789abcdef0123456789abcdef01234567",
    ] {
        assert!(is_valid_build_id(valid), "expected valid: {valid}");
        assert_eq!(
            normalize_build_id(&format!(" {valid} ")),
            Some(valid.to_owned())
        );
        assert_eq!(build_id_label(Some(valid)), valid);
    }

    let too_long = "a".repeat(65);
    for invalid in [
        "",
        "   ",
        "unknown",
        "UNKNOWN",
        "Unknown",
        ".hidden",
        "a..b",
        "feat/branch",
        "/Users/dev/repo",
        "C:\\repo",
        "secret=token",
        "id:123",
        "has space",
        "line\nbreak",
        "0.5.0+meta",
        too_long.as_str(),
    ] {
        assert!(!is_valid_build_id(invalid), "expected invalid: {invalid}");
        assert_eq!(normalize_build_id(invalid), None);
        assert_eq!(build_id_label(Some(invalid)), UNKNOWN_BUILD_ID);
    }
    assert_eq!(build_id_label(None), UNKNOWN_BUILD_ID);
    assert!(CLI_VERSION.starts_with(PACKAGE_VERSION));
}

#[test]
fn env_override_takes_precedence_and_empty_or_invalid_override_yields_unknown()
-> Result<(), Box<dyn Error>> {
    let temp = TempDir::new("env-override")?;
    let git = temp.path().join(".git");
    fs::create_dir_all(git.join("refs/heads"))?;
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
    fs::write(
        git.join("refs/heads/main"),
        "e07798644c06e91746502f130b3e5650f4debd33\n",
    )?;

    let explicit = resolve_build_id(Some("2cda288-local"), temp.path());
    assert_eq!(explicit.build_id.as_deref(), Some("2cda288-local"));
    assert!(!explicit.invalid_env);
    assert!(explicit.watched_paths.is_empty());

    let empty = resolve_build_id(Some("   "), temp.path());
    assert_eq!(empty.build_id, None);
    assert!(!empty.invalid_env);

    let invalid = resolve_build_id(Some("feat/private-branch"), temp.path());
    assert_eq!(invalid.build_id, None);
    assert!(invalid.invalid_env);
    Ok(())
}

#[test]
fn resolves_git_head_from_loose_ref_packed_refs_detached_head_and_worktree()
-> Result<(), Box<dyn Error>> {
    let loose = TempDir::new("loose-ref")?;
    let nested = loose.path().join("crates/domain");
    fs::create_dir_all(&nested)?;
    fs::create_dir_all(loose.path().join(".git/refs/heads"))?;
    fs::write(
        loose.path().join(".git/HEAD"),
        "ref: refs/heads/feat/secret-branch\n",
    )?;
    fs::create_dir_all(loose.path().join(".git/refs/heads/feat"))?;
    fs::write(
        loose.path().join(".git/refs/heads/feat/secret-branch"),
        "E07798644C06E91746502F130B3E5650F4DEBD33\n",
    )?;
    let resolved = resolve_build_id(None, &nested);
    assert_eq!(resolved.build_id.as_deref(), Some("e07798644c06"));
    assert!(!resolved.watched_paths.is_empty());

    let packed = TempDir::new("packed-refs")?;
    fs::create_dir_all(packed.path().join(".git/refs/heads"))?;
    fs::write(packed.path().join(".git/HEAD"), "ref: refs/heads/main\n")?;
    fs::write(
        packed.path().join(".git/packed-refs"),
        "# pack-refs with: peeled\n2cda28819f5af4dda32e7d79958a46a417ce2119 refs/heads/main\n^0000000000000000000000000000000000000000\n",
    )?;
    let resolved = resolve_build_id(None, packed.path());
    assert_eq!(resolved.build_id.as_deref(), Some("2cda28819f5a"));

    let detached = TempDir::new("detached")?;
    fs::create_dir_all(detached.path().join(".git"))?;
    fs::write(
        detached.path().join(".git/HEAD"),
        "735fdc429f6e3ead37ea9527d9260060988d87b6\n",
    )?;
    let resolved = resolve_build_id(None, detached.path());
    assert_eq!(resolved.build_id.as_deref(), Some("735fdc429f6e"));

    let wt_root = TempDir::new("worktree")?;
    let common_git = wt_root.path().join("repo/.git");
    let worktree_git = common_git.join("worktrees/wt-1");
    let worktree_dir = wt_root.path().join("wt-1");
    fs::create_dir_all(common_git.join("refs/heads"))?;
    fs::create_dir_all(&worktree_git)?;
    fs::create_dir_all(&worktree_dir)?;
    fs::write(
        worktree_dir.join(".git"),
        format!("gitdir: {}\n", worktree_git.display()),
    )?;
    fs::write(worktree_git.join("commondir"), "../..\n")?;
    fs::write(worktree_git.join("HEAD"), "ref: refs/heads/main\n")?;
    fs::write(
        common_git.join("refs/heads/main"),
        "abcdef0123456789abcdef0123456789abcdef01\n",
    )?;
    let resolved = resolve_build_id(None, &worktree_dir);
    assert_eq!(resolved.build_id.as_deref(), Some("abcdef012345"));

    let no_git = TempDir::new("no-git")?;
    let resolved = resolve_build_id(None, no_git.path());
    assert_eq!(resolved.build_id, None);
    assert!(!resolved.invalid_env);

    let corrupt = TempDir::new("corrupt-head")?;
    fs::create_dir_all(corrupt.path().join(".git"))?;
    fs::write(corrupt.path().join(".git/HEAD"), "ref: ../../etc/passwd\n")?;
    assert_eq!(resolve_build_id(None, corrupt.path()).build_id, None);
    fs::write(corrupt.path().join(".git/HEAD"), "not-a-sha\n")?;
    assert_eq!(resolve_build_id(None, corrupt.path()).build_id, None);
    Ok(())
}
