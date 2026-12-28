use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_process::command::{CommandOutput, execute_command};
use agent_supervisor_runtime::self_update::{
    SelfUpdateRunConfig, SelfUpdateRunner, SelfUpdateStatus, SystemSelfUpdateRunner,
    discover_checkout, run_with_runner,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempCheckout {
    root: PathBuf,
    checkout: PathBuf,
    writer: PathBuf,
}

impl TempCheckout {
    fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "supervisor-self-update-{name}-{}-{id}",
            std::process::id()
        ));
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        let remote = root.join("origin.git");
        let checkout = root.join("checkout");
        let writer = root.join("writer");
        fs::create_dir_all(&root)?;

        git(
            &root,
            &["init", "--bare", "--initial-branch=main", "origin.git"],
        )?;
        git(&root, &["clone", remote_arg(&remote)?.as_str(), "writer"])?;
        git(&writer, &["config", "user.name", "Test Bot"])?;
        git(&writer, &["config", "user.email", "test@example.invalid"])?;

        write_crate(&writer, "1.0.0", "println!(\"agent-supervisor 1.0.0\");")?;
        git(&writer, &["add", "."])?;
        git(&writer, &["commit", "-m", "chore: initial release"])?;
        git(&writer, &["push", "-u", "origin", "main"])?;

        git(&root, &["clone", remote_arg(&remote)?.as_str(), "checkout"])?;
        git(&checkout, &["config", "user.name", "Test Bot"])?;
        git(&checkout, &["config", "user.email", "test@example.invalid"])?;

        build_initial_binary(&checkout)?;
        Ok(Self {
            root,
            checkout,
            writer,
        })
    }

    fn push_main_commit(&self, version: &str, body: &str) -> Result<String, Box<dyn Error>> {
        write_crate(&self.writer, version, body)?;
        git(&self.writer, &["add", "."])?;
        git(
            &self.writer,
            &["commit", "-m", &format!("feat: release {version}")],
        )?;
        git(&self.writer, &["push", "origin", "main"])?;
        git_stdout(&self.writer, &["rev-parse", "HEAD"])
    }

    fn checkout_head(&self) -> Result<String, Box<dyn Error>> {
        git_stdout(&self.checkout, &["rev-parse", "HEAD"])
    }

    fn binary_path(&self) -> PathBuf {
        self.checkout
            .join("target")
            .join("release")
            .join(format!("agent-supervisor{}", std::env::consts::EXE_SUFFIX))
    }

    fn run_binary_version(&self) -> Result<String, Box<dyn Error>> {
        let output = Command::new(self.binary_path()).arg("--version").output()?;
        if !output.status.success() {
            return Err(format!(
                "binary exited {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn run_update(&self) -> agent_supervisor_runtime::self_update::SelfUpdateReport {
        self.run_update_from(None)
    }

    fn run_update_from(
        &self,
        current_exe: Option<PathBuf>,
    ) -> agent_supervisor_runtime::self_update::SelfUpdateReport {
        let config = SelfUpdateRunConfig {
            checkout: Some(self.checkout.clone()),
            current_exe,
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(120),
        };
        run_with_runner(&config, &TestGitRunner)
    }
}

struct TestGitRunner;

impl SelfUpdateRunner for TestGitRunner {
    fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = git_command(root, &[]);
        command
            .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-C"])
            .arg(root)
            .args(args);
        execute_command(&mut command, Duration::from_secs(30)).map_err(|err| format!("{err:?}"))
    }

    fn build_release(&self, root: &Path) -> Result<CommandOutput, String> {
        SystemSelfUpdateRunner {
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(120),
        }
        .build_release(root)
    }

    fn verify_binary(&self, binary: &Path) -> Result<(), String> {
        SystemSelfUpdateRunner {
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(120),
        }
        .verify_binary(binary)
    }
}

impl Drop for TempCheckout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn remote_arg(path: &Path) -> Result<String, Box<dyn Error>> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "non-UTF-8 temp path".into())
}

fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(dir)
        .args(args);
    command
}

fn git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let output = git_command(dir, args).output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

fn git_stdout(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = git_command(dir, args).output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn write_crate(dir: &Path, version: &str, body: &str) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(dir.join("src"))?;
    fs::write(dir.join(".gitignore"), "/target\n")?;
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"agent-supervisor\"\nversion = \"{version}\"\nedition = \"2024\"\n"
        ),
    )?;
    fs::write(
        dir.join("Cargo.lock"),
        format!(
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"agent-supervisor\"\nversion = \"{version}\"\n"
        ),
    )?;
    fs::write(
        dir.join("src/main.rs"),
        format!("fn main() {{\n    {body}\n}}\n"),
    )?;
    Ok(())
}

fn build_initial_binary(dir: &Path) -> Result<(), Box<dyn Error>> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .args(["build", "--release", "--locked"])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "initial cargo build failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

#[test]
fn up_to_date_checkout_does_not_rebuild() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("up-to-date")?;
    let initial_head = repo.checkout_head()?;
    let mtime_before = fs::metadata(repo.binary_path())?.modified()?;

    let report = repo.run_update();
    assert_eq!(report.status, SelfUpdateStatus::UpToDate);
    assert_eq!(report.branch.as_deref(), Some("main"));
    assert_eq!(report.from_commit.as_deref(), Some(initial_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(initial_head.as_str()));
    assert_eq!(report.reason, None);
    assert_eq!(fs::metadata(repo.binary_path())?.modified()?, mtime_before);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn clean_main_fast_forwards_and_rebuilds_release_binary() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("success")?;
    let before_head = repo.checkout_head()?;
    let after_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;

    let binary_path = repo.binary_path().canonicalize()?;
    let report = repo.run_update_from(Some(binary_path.clone()));
    assert_eq!(report.status, SelfUpdateStatus::Updated, "{report:?}");
    assert_eq!(report.branch.as_deref(), Some("main"));
    assert_eq!(report.from_commit.as_deref(), Some(before_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(after_head.as_str()));
    assert_eq!(report.binary_path.as_deref(), binary_path.to_str());
    assert_eq!(repo.checkout_head()?, after_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 2.0.0");
    Ok(())
}

#[test]
fn failed_install_rolls_back_rebuild_and_preserves_installed_binary() -> Result<(), Box<dyn Error>>
{
    let repo = TempCheckout::new("failed-install")?;
    let before_head = repo.checkout_head()?;
    let remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    let installed = repo.root.join("supervisor");
    fs::copy(repo.binary_path(), &installed)?;
    let previous = fs::read(&installed)?;
    let backup = installed.with_added_extension("self-update-backup");
    fs::create_dir(&backup)?;

    let report = repo.run_update_from(Some(installed.clone()));
    assert_eq!(report.status, SelfUpdateStatus::Failed, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some("binary_install_failed"));
    assert_eq!(report.to_commit.as_deref(), Some(remote_head.as_str()));
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    assert_eq!(fs::read(&installed)?, previous);
    assert!(
        !installed
            .with_added_extension(format!("self-update-{}", std::process::id()))
            .exists()
    );

    fs::remove_dir(&backup)?;
    let retry = repo.run_update_from(Some(installed.clone()));
    assert_eq!(retry.status, SelfUpdateStatus::Updated, "{retry:?}");
    assert_eq!(repo.checkout_head()?, remote_head);
    assert_eq!(fs::read(&installed)?, fs::read(repo.binary_path())?);
    assert_eq!(fs::read(backup)?, previous);
    Ok(())
}

#[test]
fn dirty_checkout_skips_update_and_keeps_current_binary() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("dirty")?;
    let before_head = repo.checkout_head()?;
    let remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    fs::write(repo.checkout.join("untracked.txt"), "local edits\n")?;

    let report = repo.run_update();
    assert_eq!(report.status, SelfUpdateStatus::Skipped, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some("dirty_checkout"));
    assert_eq!(report.from_commit.as_deref(), Some(before_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(remote_head.as_str()));
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn modified_tracked_file_is_treated_as_dirty() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("dirty-tracked")?;
    let before_head = repo.checkout_head()?;
    let remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    fs::write(
        repo.checkout.join("src/main.rs"),
        "fn main() { println!(\"local\"); }\n",
    )?;

    let report = repo.run_update();
    assert_eq!(report.status, SelfUpdateStatus::Skipped, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some("dirty_checkout"));
    assert_eq!(report.from_commit.as_deref(), Some(before_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(remote_head.as_str()));
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn non_main_branch_skips_update_and_keeps_current_binary() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("branch")?;
    let before_head = repo.checkout_head()?;
    let remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    git(&repo.checkout, &["checkout", "-b", "feature/work"])?;

    let report = repo.run_update();
    assert_eq!(report.status, SelfUpdateStatus::Skipped, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some("not_on_main"));
    assert_eq!(report.branch.as_deref(), Some("feature/work"));
    assert_eq!(report.from_commit.as_deref(), Some(before_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(remote_head.as_str()));
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn detached_head_and_diverged_main_skip_update() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("detached-diverged")?;
    let before_head = repo.checkout_head()?;
    let _remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;

    git(&repo.checkout, &["checkout", "--detach", &before_head])?;
    let detached = repo.run_update();
    assert_eq!(detached.status, SelfUpdateStatus::Skipped, "{detached:?}");
    assert_eq!(detached.reason.as_deref(), Some("not_on_main"));
    assert_eq!(detached.branch, None);

    git(&repo.checkout, &["checkout", "main"])?;
    fs::write(repo.checkout.join("local.txt"), "local commit\n")?;
    git(&repo.checkout, &["add", "local.txt"])?;
    git(&repo.checkout, &["commit", "-m", "chore: local commit"])?;
    let diverged = repo.run_update();
    assert_eq!(diverged.status, SelfUpdateStatus::Skipped, "{diverged:?}");
    assert_eq!(diverged.reason.as_deref(), Some("cannot_fast_forward"));
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn failed_rebuild_rolls_back_checkout_and_keeps_current_binary() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("failed-build")?;
    let before_head = repo.checkout_head()?;
    let broken_head = repo.push_main_commit("2.0.0", "compile_error!(\"broken build\");")?;

    let report = repo.run_update();
    assert_eq!(report.status, SelfUpdateStatus::Failed, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some("rebuild_failed"));
    assert_eq!(report.from_commit.as_deref(), Some(before_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(broken_head.as_str()));
    assert!(
        report
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("broken build")),
        "{report:?}"
    );
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn failed_binary_verification_restores_previous_binary_and_rolls_back() -> Result<(), Box<dyn Error>>
{
    let repo = TempCheckout::new("failed-verify")?;
    let before_head = repo.checkout_head()?;
    let bad_head = repo.push_main_commit("2.0.0", "std::process::exit(1);")?;

    let report = repo.run_update();
    assert_eq!(report.status, SelfUpdateStatus::Failed, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some("binary_verification_failed"));
    assert_eq!(report.from_commit.as_deref(), Some(before_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(bad_head.as_str()));
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[cfg(unix)]
#[test]
fn discover_checkout_follows_binary_symlink_to_source_checkout() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;

    let repo = TempCheckout::new("symlink")?;
    let link_dir = repo.root.join("bin");
    fs::create_dir_all(&link_dir)?;
    let link = link_dir.join("agent-supervisor");
    symlink(repo.binary_path(), &link)?;

    let discovered = discover_checkout(&link).ok_or("expected discovered checkout")?;
    assert_eq!(discovered, repo.checkout.canonicalize()?);
    Ok(())
}
