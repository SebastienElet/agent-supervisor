use std::{
    error::Error,
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub(super) use crate::self_update_support::write_crate;
use crate::{self_update_support::install_cached_binary, temp::run_git};

pub(super) fn init_git_repos(root: &Path) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    let remote = root.join("origin.git");
    let checkout = root.join("checkout");
    let writer = root.join("writer");
    run_git(
        root,
        &["init", "--bare", "--initial-branch=main", "origin.git"],
    )?;
    let remote_str = remote.to_str().ok_or("non-UTF-8 remote path")?;
    run_git(root, &["clone", remote_str, "writer"])?;
    run_git(&writer, &["config", "user.name", "Test Bot"])?;
    run_git(&writer, &["config", "user.email", "test@example.invalid"])?;
    write_crate(
        &writer,
        "1.0.0",
        "println!(\"agent-supervisor 1.0.0-initial\");",
    )?;
    run_git(&writer, &["add", "."])?;
    run_git(&writer, &["commit", "-m", "chore: initial release"])?;
    run_git(&writer, &["push", "-u", "origin", "main"])?;

    run_git(root, &["clone", remote_str, "checkout"])?;
    run_git(&checkout, &["config", "user.name", "Test Bot"])?;
    run_git(&checkout, &["config", "user.email", "test@example.invalid"])?;
    Ok((checkout, writer))
}

pub(super) fn install_cached_initial_binary(
    cargo_bin: &Path,
    checkout: &Path,
) -> Result<(), Box<dyn Error>> {
    static INITIAL_BINARY: OnceLock<Result<Vec<u8>, String>> = OnceLock::new();
    install_cached_binary(
        &INITIAL_BINARY,
        cargo_bin.as_os_str(),
        checkout,
        "cli-self-update-seed",
        "println!(\"agent-supervisor 1.0.0-initial\");",
    )
}
