use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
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
    static INITIAL_BINARY: OnceLock<Result<Vec<u8>, String>> = OnceLock::new();
    let bytes = INITIAL_BINARY.get_or_init(|| {
        let build = || -> Result<Vec<u8>, Box<dyn Error>> {
            let seed_dir = std::env::temp_dir().join(format!(
                "supervisor-self-update-seed-{}",
                std::process::id()
            ));
            if seed_dir.exists() {
                fs::remove_dir_all(&seed_dir)?;
            }
            write_crate(&seed_dir, "1.0.0", "println!(\"agent-supervisor 1.0.0\");")?;
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let output = Command::new(cargo)
                .current_dir(&seed_dir)
                .env_remove("CARGO_TARGET_DIR")
                .args(["build", "--release", "--locked"])
                .output()?;
            if !output.status.success() {
                let _ = fs::remove_dir_all(&seed_dir);
                return Err(format!(
                    "initial cargo build failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                )
                .into());
            }
            let built = seed_dir
                .join("target")
                .join("release")
                .join(format!("agent-supervisor{}", std::env::consts::EXE_SUFFIX));
            let bytes = fs::read(&built)?;
            let _ = fs::remove_dir_all(&seed_dir);
            Ok(bytes)
        };
        build().map_err(|err| err.to_string())
    });
    let bytes = bytes.as_ref().map_err(Clone::clone)?;
    let release_dir = dir.join("target").join("release");
    fs::create_dir_all(&release_dir)?;
    let target_bin = release_dir.join(format!("agent-supervisor{}", std::env::consts::EXE_SUFFIX));
    fs::write(&target_bin, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&target_bin, fs::Permissions::from_mode(0o755))?;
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

mod pass_dispatch_regression {
    use super::*;
    use agent_supervisor_domain::{
        ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, Comment, CommitSha,
        ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest, PullRequestInput,
        PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
    };
    use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy};
    use agent_supervisor_process::{
        herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
        route::{CodexbarRunner, GuardWindow, Provider, RunnerError},
    };
    use agent_supervisor_runtime::{
        inspection::read_snapshot_at,
        observations::Observations,
        plan::PlanPolicy,
        run::{
            AdapterSource, BlockedConfig, DisabledWakeupDispatcher, HerdrSource, RunError,
            RunPassOptions, RunStatus, WakeupBatch, WakeupDispatcher, WakeupOutcome,
            execute_run_pass_with_self_update_runner,
        },
    };
    use agent_supervisor_store::{
        control,
        session_events::SessionEventConfig,
        store::{MachineState, RunLock, RunLockAcquisition, RunMode, StateStore},
    };
    use std::{collections::BTreeMap, sync::atomic::AtomicUsize};

    struct StaticHerdr(HerdrSnapshot);

    impl HerdrSource for StaticHerdr {
        fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
            Ok(self.0.clone())
        }
    }

    struct StaticAdapter(AdapterResult);

    impl AdapterSource for StaticAdapter {
        fn adapter_id(&self) -> AdapterId {
            AdapterId::Github
        }

        fn collect(
            &self,
            _previous: Option<&ApiConsumption>,
            _now: Timestamp,
        ) -> Result<AdapterResult, RunError> {
            Ok(self.0.clone())
        }
    }

    struct CodexEligible;

    impl CodexbarRunner for CodexEligible {
        fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
            if provider != Provider::Codex {
                return Err(RunnerError::SpawnFailed("unavailable".to_owned()));
            }
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: include_str!("../../../../tests/fixtures/codexbar/codex_usage_ok.json")
                    .to_owned(),
                stderr: String::new(),
            })
        }

        fn run_guard(
            &self,
            _provider: Provider,
            _window: GuardWindow,
        ) -> Result<CommandOutput, RunnerError> {
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: include_str!("../../../../tests/fixtures/codexbar/codex_guard_ok.json")
                    .to_owned(),
                stderr: String::new(),
            })
        }
    }

    struct FailingWakeupDispatcher {
        message: &'static str,
        pause_on_dispatch: Option<StateStore>,
        fail_on_recover: bool,
    }

    impl FailingWakeupDispatcher {
        const fn dispatch_error(message: &'static str) -> Self {
            Self {
                message,
                pause_on_dispatch: None,
                fail_on_recover: false,
            }
        }
    }

    impl WakeupDispatcher for FailingWakeupDispatcher {
        fn recover(
            &self,
            _lock: &RunLock,
            _state: &mut MachineState,
            _now: &Timestamp,
        ) -> Result<(), RunError> {
            if self.fail_on_recover {
                return Err(RunError::WakeupDispatch {
                    message: self.message.to_owned(),
                });
            }
            Ok(())
        }

        fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
            if let Some(store) = &self.pause_on_dispatch {
                control::set_paused(store.paths(), true).map_err(RunError::Store)?;
            }
            Err(RunError::WakeupDispatch {
                message: self.message.to_owned(),
            })
        }
    }

    struct SimulatedSelfUpdateRunner {
        version_banner: String,
        lock_probe: Option<StateStore>,
        observed_lock_busy: std::sync::atomic::AtomicBool,
        observed_update_lock_busy: std::sync::atomic::AtomicBool,
        git_calls: AtomicUsize,
        build_calls: AtomicUsize,
        verify_calls: AtomicUsize,
    }

    impl SimulatedSelfUpdateRunner {
        fn new(version_banner: &str, lock_probe: Option<StateStore>) -> Self {
            Self {
                version_banner: version_banner.to_owned(),
                lock_probe,
                observed_lock_busy: std::sync::atomic::AtomicBool::new(false),
                observed_update_lock_busy: std::sync::atomic::AtomicBool::new(false),
                git_calls: AtomicUsize::new(0),
                build_calls: AtomicUsize::new(0),
                verify_calls: AtomicUsize::new(0),
            }
        }

        fn total_calls(&self) -> usize {
            self.git_calls.load(Ordering::SeqCst)
                + self.build_calls.load(Ordering::SeqCst)
                + self.verify_calls.load(Ordering::SeqCst)
        }
    }

    impl SelfUpdateRunner for SimulatedSelfUpdateRunner {
        fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
            self.git_calls.fetch_add(1, Ordering::SeqCst);
            TestGitRunner.git(root, args)
        }

        fn build_release(&self, root: &Path) -> Result<CommandOutput, String> {
            self.build_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(store) = &self.lock_probe {
                let busy = matches!(store.try_acquire_run_lock(), Ok(RunLockAcquisition::Busy));
                self.observed_lock_busy.store(busy, Ordering::SeqCst);
                let update_busy = matches!(
                    agent_supervisor_runtime::self_update::try_acquire_lock(store.paths()),
                    Ok(agent_supervisor_runtime::self_update::SelfUpdateLockAcquisition::Busy)
                );
                self.observed_update_lock_busy
                    .store(update_busy, Ordering::SeqCst);
            }
            let release_dir = root.join("target").join("release");
            fs::create_dir_all(&release_dir).map_err(|error| error.to_string())?;
            let binary =
                release_dir.join(format!("agent-supervisor{}", std::env::consts::EXE_SUFFIX));
            fs::write(
                &binary,
                format!("#!/bin/sh\necho '{}'\n", self.version_banner),
            )
            .map_err(|error| error.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))
                    .map_err(|error| error.to_string())?;
            }
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        fn verify_binary(&self, binary: &Path) -> Result<(), String> {
            self.verify_calls.fetch_add(1, Ordering::SeqCst);
            if !binary.is_file() {
                return Err("simulated rebuilt binary missing".to_owned());
            }
            Ok(())
        }
    }

    fn empty_herdr() -> Result<StaticHerdr, Box<dyn Error>> {
        Ok(StaticHerdr(parse_snapshot_str(include_str!(
            "../../../../tests/fixtures/herdr/snapshot_no_agents.json"
        ))?))
    }

    fn adapter_snapshot(
        collected_at: &str,
        comments: Vec<Comment>,
    ) -> Result<AdapterResult, Box<dyn Error>> {
        let pr = PullRequest::new(PullRequestInput {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(41)?,
            title: NonEmptyText::parse("Fix dispatch")?,
            source_branch: None,
            destination_branch: None,
            state: PullRequestState::Open,
            is_draft: false,
            head_sha: CommitSha::parse("1111111111111111111111111111111111111111")?,
            author: ActorId::parse("alice")?,
            updated_at: Timestamp::parse(collected_at)?,
            ci_runs: Vec::new(),
            reviews: Vec::new(),
            requested_reviewers: None,
            review_viewer: None,
            comments,
            threads: Vec::new(),
            tasks: Vec::new(),
        })?;
        Ok(AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at: Timestamp::parse(collected_at)?,
            api_consumption: ApiConsumption::new(
                ConsumptionUnit::Points,
                1,
                Some(4999),
                Some(5000),
                Some(Timestamp::parse("2026-12-15T15:00:00Z")?),
            )?,
            pull_requests: vec![pr],
            tickets: Vec::new(),
            partial_errors: Vec::new(),
        })?)
    }

    fn new_comment(id: &str, at: &str) -> Result<Comment, Box<dyn Error>> {
        let stamp = Timestamp::parse(at)?;
        Ok(Comment::new(
            ExternalId::parse(id)?,
            ActorId::parse("bob")?,
            stamp.clone(),
            stamp,
        )?)
    }

    fn pass_options<'a>(
        planning: &'a PlanPolicy,
        wakeup: &'a WakeupPolicy,
        self_update: Option<&'a SelfUpdateRunConfig>,
    ) -> RunPassOptions<'a> {
        RunPassOptions {
            planning,
            cleanup: None,
            incidents: None,
            self_update,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            policy: wakeup,
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
            session_events: SessionEventConfig::default(),
        }
    }

    fn trusted_planning() -> Result<PlanPolicy, Box<dyn Error>> {
        Ok(PlanPolicy {
            repositories: BTreeMap::from([(
                RepositoryId::parse("acme/service")?,
                RepositoryRule {
                    policy: RepositoryPolicy::Trusted,
                    user: Some("alice".to_owned()),
                    active_cap: None,
                },
            )]),
            ..PlanPolicy::default()
        })
    }

    fn seed_baseline(
        store: &StateStore,
        herdr: &StaticHerdr,
        planning: &PlanPolicy,
        wakeup: &WakeupPolicy,
    ) -> Result<(), Box<dyn Error>> {
        let baseline_adapter = StaticAdapter(adapter_snapshot("2026-12-15T14:00:00Z", Vec::new())?);
        let baseline = execute_run_pass_with_self_update_runner(
            store,
            Timestamp::parse("2026-12-15T14:00:00Z")?,
            herdr,
            &[&baseline_adapter],
            &CodexEligible,
            &DisabledWakeupDispatcher,
            None,
            pass_options(planning, wakeup, None),
        );
        assert_eq!(baseline.result?.status, RunStatus::BaselineInitialized);
        Ok(())
    }

    #[test]
    fn wakeup_dispatch_error_runs_simulated_self_update_outside_run_lock_and_records_observations()
    -> Result<(), Box<dyn Error>> {
        let repo = TempCheckout::new("pass-dispatch-failure")?;
        let after_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
        let installed = repo.root.join("installed-agent-supervisor");
        fs::copy(repo.binary_path(), &installed)?;
        let previous_bytes = fs::read(&installed)?;

        let store = StateStore::new(repo.root.join("state"), RunMode::Live);
        let herdr = empty_herdr()?;
        let planning = trusted_planning()?;
        let wakeup = WakeupPolicy::default();
        seed_baseline(&store, &herdr, &planning, &wakeup)?;

        let self_update_cfg = SelfUpdateRunConfig {
            checkout: Some(repo.checkout.clone()),
            current_exe: Some(installed.clone()),
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(30),
        };
        let updater =
            SimulatedSelfUpdateRunner::new("agent-supervisor 2.0.0-simulated", Some(store.clone()));
        let adapter = StaticAdapter(adapter_snapshot(
            "2026-12-15T14:05:00Z",
            vec![new_comment("c-fail-1", "2026-12-15T14:04:00Z")?],
        )?);
        let dispatcher = FailingWakeupDispatcher::dispatch_error("simulated wakeup dispatch boom");

        let outcome = execute_run_pass_with_self_update_runner(
            &store,
            Timestamp::parse("2026-12-15T14:05:00Z")?,
            &herdr,
            &[&adapter],
            &CodexEligible,
            &dispatcher,
            Some(&updater),
            pass_options(&planning, &wakeup, Some(&self_update_cfg)),
        );

        assert!(
            matches!(
                &outcome.result,
                Err(RunError::WakeupDispatch { message }) if message == "simulated wakeup dispatch boom"
            ),
            "{:?}",
            outcome.result
        );
        assert!(
            !updater.observed_lock_busy.load(Ordering::SeqCst),
            "run lock must be released before simulated self-update runs"
        );
        assert!(
            updater.observed_update_lock_busy.load(Ordering::SeqCst),
            "dedicated self-update lock must be held during simulated self-update"
        );
        assert_eq!(updater.build_calls.load(Ordering::SeqCst), 1);
        assert_eq!(updater.verify_calls.load(Ordering::SeqCst), 1);

        let update = outcome
            .self_update
            .as_ref()
            .ok_or("expected self_update outcome")?;
        assert_eq!(update.status, SelfUpdateStatus::Updated, "{update:?}");
        assert_eq!(update.to_commit.as_deref(), Some(after_head.as_str()));
        assert_eq!(repo.checkout_head()?, after_head);
        assert_eq!(
            String::from_utf8(fs::read(&installed)?)?.trim(),
            "#!/bin/sh\necho 'agent-supervisor 2.0.0-simulated'"
        );
        let backup = installed.with_added_extension("self-update-backup");
        assert_eq!(fs::read(&backup)?, previous_bytes);

        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("run lock must be released after failed pass".into());
        };
        lock.release()?;

        let observations = Observations::load(store.paths())?;
        let last_pass = observations.passes.last().ok_or("expected last pass")?;
        assert_eq!(last_pass.outcome, "failed");
        assert!(last_pass.failed_wakeup);
        assert_eq!(last_pass.errors, vec!["wakeup_delivery_failed"]);
        assert_eq!(last_pass.self_update.as_ref(), Some(update));
        let last_update = observations
            .last_self_update
            .as_ref()
            .ok_or("expected last_self_update")?;
        assert_eq!(last_update.at.as_str(), "2026-12-15T14:05:00Z");
        assert_eq!(&last_update.report, update);

        let snapshot = read_snapshot_at(&store, Some("2026-12-15T14:06:00Z"))?;
        assert_eq!(
            snapshot.status.pointer("/self_update/status"),
            Some(&serde_json::json!("updated"))
        );
        assert_eq!(
            snapshot.status.pointer("/last_attempt/outcome"),
            Some(&serde_json::json!("failed"))
        );
        assert_eq!(
            snapshot.status.pointer("/last_attempt/self_update/status"),
            Some(&serde_json::json!("updated"))
        );
        assert_eq!(
            snapshot.status.pointer("/failed_wakeups"),
            Some(&serde_json::json!(1))
        );
        Ok(())
    }

    #[test]
    fn wakeup_dispatch_error_preserves_install_guard_rollback_and_failure_visibility()
    -> Result<(), Box<dyn Error>> {
        let repo = TempCheckout::new("pass-dispatch-install-guard")?;
        let before_head = repo.checkout_head()?;
        let remote_head =
            repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
        let installed = repo.root.join("installed-agent-supervisor");
        fs::copy(repo.binary_path(), &installed)?;
        let previous_bytes = fs::read(&installed)?;
        let blocking_backup = installed.with_added_extension("self-update-backup");
        fs::create_dir(&blocking_backup)?;

        let store = StateStore::new(repo.root.join("state"), RunMode::Live);
        let herdr = empty_herdr()?;
        let planning = trusted_planning()?;
        let wakeup = WakeupPolicy::default();
        seed_baseline(&store, &herdr, &planning, &wakeup)?;

        let self_update_cfg = SelfUpdateRunConfig {
            checkout: Some(repo.checkout.clone()),
            current_exe: Some(installed.clone()),
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(30),
        };
        let updater = SimulatedSelfUpdateRunner::new("agent-supervisor 2.0.0-blocked", None);
        let adapter = StaticAdapter(adapter_snapshot(
            "2026-12-15T14:05:00Z",
            vec![new_comment("c-fail-guard", "2026-12-15T14:04:00Z")?],
        )?);
        let dispatcher = FailingWakeupDispatcher::dispatch_error("dispatch failed before install");

        let outcome = execute_run_pass_with_self_update_runner(
            &store,
            Timestamp::parse("2026-12-15T14:05:00Z")?,
            &herdr,
            &[&adapter],
            &CodexEligible,
            &dispatcher,
            Some(&updater),
            pass_options(&planning, &wakeup, Some(&self_update_cfg)),
        );

        assert!(matches!(
            &outcome.result,
            Err(RunError::WakeupDispatch { message }) if message == "dispatch failed before install"
        ));
        let update = outcome
            .self_update
            .as_ref()
            .ok_or("expected self_update report")?;
        assert_eq!(update.status, SelfUpdateStatus::Failed, "{update:?}");
        assert_eq!(update.reason.as_deref(), Some("binary_install_failed"));
        assert_eq!(update.to_commit.as_deref(), Some(remote_head.as_str()));
        assert_eq!(repo.checkout_head()?, before_head);
        assert_eq!(fs::read(&installed)?, previous_bytes);
        assert!(
            !installed
                .with_added_extension(format!("self-update-{}", std::process::id()))
                .exists()
        );

        let observations = Observations::load(store.paths())?;
        assert_eq!(
            observations
                .last_self_update
                .as_ref()
                .map(|obs| obs.report.reason.as_deref()),
            Some(Some("binary_install_failed"))
        );
        assert_eq!(
            observations
                .passes
                .last()
                .and_then(|pass| pass.self_update.as_ref())
                .map(|report| report.status),
            Some(SelfUpdateStatus::Failed)
        );
        Ok(())
    }

    #[test]
    fn pause_dry_run_and_lock_guards_block_self_update_even_with_failing_dispatch()
    -> Result<(), Box<dyn Error>> {
        let repo = TempCheckout::new("pass-guards")?;
        let before_head = repo.checkout_head()?;
        let _remote_head =
            repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;

        let self_update_cfg = SelfUpdateRunConfig {
            checkout: Some(repo.checkout.clone()),
            current_exe: None,
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(30),
        };
        let herdr = empty_herdr()?;
        let planning = trusted_planning()?;
        let wakeup = WakeupPolicy::default();
        let adapter = StaticAdapter(adapter_snapshot(
            "2026-12-15T14:05:00Z",
            vec![new_comment("c-guard", "2026-12-15T14:04:00Z")?],
        )?);

        let paused_store = StateStore::new(repo.root.join("state-paused"), RunMode::Live);
        seed_baseline(&paused_store, &herdr, &planning, &wakeup)?;
        control::set_paused(paused_store.paths(), true)?;
        let paused_updater = SimulatedSelfUpdateRunner::new("unused", None);
        let paused_outcome = execute_run_pass_with_self_update_runner(
            &paused_store,
            Timestamp::parse("2026-12-15T14:05:00Z")?,
            &herdr,
            &[&adapter],
            &CodexEligible,
            &FailingWakeupDispatcher::dispatch_error("must not dispatch while paused"),
            Some(&paused_updater),
            pass_options(&planning, &wakeup, Some(&self_update_cfg)),
        );
        assert_eq!(paused_outcome.result?.status, RunStatus::Paused);
        assert_eq!(paused_outcome.self_update, None);
        assert_eq!(paused_updater.total_calls(), 0);

        let mid_pause_store = StateStore::new(repo.root.join("state-mid-pause"), RunMode::Live);
        seed_baseline(&mid_pause_store, &herdr, &planning, &wakeup)?;
        let mid_pause_updater = SimulatedSelfUpdateRunner::new("unused", None);
        let mid_pause_dispatcher = FailingWakeupDispatcher {
            message: "paused mid-pass",
            pause_on_dispatch: Some(mid_pause_store.clone()),
            fail_on_recover: false,
        };
        let mid_pause_outcome = execute_run_pass_with_self_update_runner(
            &mid_pause_store,
            Timestamp::parse("2026-12-15T14:05:00Z")?,
            &herdr,
            &[&adapter],
            &CodexEligible,
            &mid_pause_dispatcher,
            Some(&mid_pause_updater),
            pass_options(&planning, &wakeup, Some(&self_update_cfg)),
        );
        assert!(matches!(
            &mid_pause_outcome.result,
            Err(RunError::WakeupDispatch { message }) if message == "paused mid-pass"
        ));
        assert_eq!(mid_pause_outcome.self_update, None);
        assert_eq!(mid_pause_updater.total_calls(), 0);

        let dry_store = StateStore::new(repo.root.join("state-dry"), RunMode::DryRun);
        seed_baseline(&dry_store, &herdr, &planning, &wakeup)?;
        let dry_updater = SimulatedSelfUpdateRunner::new("unused", None);
        let dry_outcome = execute_run_pass_with_self_update_runner(
            &dry_store,
            Timestamp::parse("2026-12-15T14:05:00Z")?,
            &herdr,
            &[&adapter],
            &CodexEligible,
            &FailingWakeupDispatcher {
                message: "dry-run dispatch error",
                pause_on_dispatch: None,
                fail_on_recover: true,
            },
            Some(&dry_updater),
            pass_options(&planning, &wakeup, Some(&self_update_cfg)),
        );
        assert_eq!(dry_outcome.result?.status, RunStatus::Evaluated);
        assert_eq!(dry_outcome.self_update, None);
        assert_eq!(dry_updater.total_calls(), 0);

        let locked_store = StateStore::new(repo.root.join("state-locked"), RunMode::Live);
        seed_baseline(&locked_store, &herdr, &planning, &wakeup)?;
        let RunLockAcquisition::Acquired(held_lock) = locked_store.try_acquire_run_lock()? else {
            return Err("expected to acquire test lock".into());
        };
        let locked_updater = SimulatedSelfUpdateRunner::new("unused", None);
        let locked_outcome = execute_run_pass_with_self_update_runner(
            &locked_store,
            Timestamp::parse("2026-12-15T14:05:00Z")?,
            &herdr,
            &[&adapter],
            &CodexEligible,
            &FailingWakeupDispatcher::dispatch_error("must not dispatch while locked"),
            Some(&locked_updater),
            pass_options(&planning, &wakeup, Some(&self_update_cfg)),
        );
        held_lock.release()?;
        assert_eq!(locked_outcome.result?.status, RunStatus::LockedBusy);
        assert_eq!(locked_outcome.self_update, None);
        assert_eq!(locked_updater.total_calls(), 0);

        assert_eq!(repo.checkout_head()?, before_head);
        Ok(())
    }

    #[test]
    fn successful_pass_releases_run_lock_and_concurrent_pass_skips_duplicate_self_update()
    -> Result<(), Box<dyn Error>> {
        let repo = TempCheckout::new("pass-concurrent-self-update")?;
        let after_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
        let store = StateStore::new(repo.root.join("state"), RunMode::Live);
        let herdr = empty_herdr()?;
        let planning = trusted_planning()?;
        let wakeup = WakeupPolicy::default();
        seed_baseline(&store, &herdr, &planning, &wakeup)?;

        let self_update_cfg = SelfUpdateRunConfig {
            checkout: Some(repo.checkout.clone()),
            current_exe: None,
            git_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(30),
        };
        let updater =
            SimulatedSelfUpdateRunner::new("agent-supervisor 2.0.0-unlocked", Some(store.clone()));
        let adapter = StaticAdapter(adapter_snapshot("2026-12-15T14:05:00Z", Vec::new())?);
        let outcome = execute_run_pass_with_self_update_runner(
            &store,
            Timestamp::parse("2026-12-15T14:05:00Z")?,
            &herdr,
            &[&adapter],
            &CodexEligible,
            &DisabledWakeupDispatcher,
            Some(&updater),
            pass_options(&planning, &wakeup, Some(&self_update_cfg)),
        );
        let report = outcome.result?;
        assert_eq!(report.status, RunStatus::Evaluated);
        assert!(
            !updater.observed_lock_busy.load(Ordering::SeqCst),
            "run lock must be free during self-update build"
        );
        assert!(
            updater.observed_update_lock_busy.load(Ordering::SeqCst),
            "dedicated self-update lock must be held during self-update build"
        );
        let update_report = report
            .self_update
            .as_ref()
            .ok_or("expected self_update report")?;
        assert_eq!(update_report.status, SelfUpdateStatus::Updated);
        assert_eq!(
            update_report.to_commit.as_deref(),
            Some(after_head.as_str())
        );

        let agent_supervisor_runtime::self_update::SelfUpdateLockAcquisition::Acquired(
            held_update_lock,
        ) = agent_supervisor_runtime::self_update::try_acquire_lock(store.paths())?
        else {
            return Err("self-update lock must be released after update finishes".into());
        };
        let skipped_updater = SimulatedSelfUpdateRunner::new("unused", None);
        let next_adapter = StaticAdapter(adapter_snapshot("2026-12-15T14:07:00Z", Vec::new())?);
        let concurrent_outcome = execute_run_pass_with_self_update_runner(
            &store,
            Timestamp::parse("2026-12-15T14:07:00Z")?,
            &herdr,
            &[&next_adapter],
            &CodexEligible,
            &DisabledWakeupDispatcher,
            Some(&skipped_updater),
            pass_options(&planning, &wakeup, Some(&self_update_cfg)),
        );
        held_update_lock.release()?;

        let concurrent_report = concurrent_outcome.result?;
        assert_eq!(concurrent_report.status, RunStatus::Evaluated);
        let skipped = concurrent_report
            .self_update
            .as_ref()
            .ok_or("expected skipped self_update report")?;
        assert_eq!(skipped.status, SelfUpdateStatus::Skipped);
        assert_eq!(skipped.reason.as_deref(), Some("update_in_progress"));
        assert_eq!(skipped_updater.total_calls(), 0);

        let observations = Observations::load(store.paths())?;
        let last_update = observations
            .last_self_update
            .as_ref()
            .ok_or("expected last_self_update preserved")?;
        assert_eq!(last_update.report.status, SelfUpdateStatus::Updated);
        assert_eq!(
            last_update.report.to_commit.as_deref(),
            Some(after_head.as_str())
        );
        Ok(())
    }
}
