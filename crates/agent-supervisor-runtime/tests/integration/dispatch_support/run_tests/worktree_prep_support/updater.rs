use std::{
    fs,
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::command::CommandOutput;
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{BlockedConfig, RunPassOptions},
    self_update::{
        SelfUpdateLockAcquisition, SelfUpdateRunConfig, SelfUpdateRunner, try_acquire_lock,
    },
};
use agent_supervisor_store::store::{RunLockAcquisition, StateStore};

use super::git_helpers::{commit_file, init_repo, run_git};

pub(in super::super) struct SimUpdater {
    pub store: StateStore,
    pub observed_run_lock_busy: AtomicBool,
    pub observed_update_lock_busy: AtomicBool,
    pub build_calls: AtomicUsize,
}

impl SimUpdater {
    pub(in super::super) const fn new(store: StateStore) -> Self {
        Self {
            store,
            observed_run_lock_busy: AtomicBool::new(false),
            observed_update_lock_busy: AtomicBool::new(false),
            build_calls: AtomicUsize::new(0),
        }
    }
}

impl SelfUpdateRunner for SimUpdater {
    fn git(&self, root: &Path, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        let output = command
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["-C"])
            .arg(root)
            .args(args)
            .output()
            .map_err(|err| err.to_string())?;
        Ok(CommandOutput {
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn build_release(&self, root: &Path) -> Result<CommandOutput, String> {
        self.build_calls.fetch_add(1, Ordering::SeqCst);
        if matches!(
            self.store.try_acquire_run_lock(),
            Ok(RunLockAcquisition::Busy)
        ) {
            self.observed_run_lock_busy.store(true, Ordering::SeqCst);
        }
        if matches!(
            try_acquire_lock(self.store.paths()),
            Ok(SelfUpdateLockAcquisition::Busy)
        ) {
            self.observed_update_lock_busy.store(true, Ordering::SeqCst);
        }
        let binary = root.join("target/release/agent-supervisor");
        if let Some(parent) = binary.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        fs::write(&binary, "#!/bin/sh\necho 'agent-supervisor 2.0.0-sim'\n")
            .map_err(|err| err.to_string())?;
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn verify_binary(&self, _binary: &Path) -> Result<(), String> {
        Ok(())
    }

    fn validate_config(&self, _binary: &Path, _config_dir: &Path) -> Result<(), String> {
        Ok(())
    }
}

pub(in super::super) fn setup_self_update_fixture(
    root: &Path,
) -> Result<(SelfUpdateRunConfig, String), Box<dyn std::error::Error>> {
    let remote = root.join("su-remote.git");
    fs::create_dir_all(&remote)?;
    run_git(&remote, &["init", "--bare", "-b", "main"])?;
    let checkout = root.join("su-checkout");
    init_repo(&checkout, Some(&remote.to_string_lossy()))?;
    run_git(&checkout, &["push", "-u", "origin", "main"])?;

    let pusher = root.join("su-pusher");
    run_git(
        root,
        &[
            "clone",
            &remote.to_string_lossy(),
            &pusher.to_string_lossy(),
        ],
    )?;
    run_git(&pusher, &["config", "user.name", "Test User"])?;
    run_git(&pusher, &["config", "user.email", "test@example.com"])?;
    let after_head = commit_file(&pusher, "README.md", "v2\n", "v2")?;
    run_git(&pusher, &["push", "origin", "main"])?;

    let installed = root.join("installed-bin");
    fs::write(&installed, "#!/bin/sh\necho 'agent-supervisor 1.0.0'\n")?;
    Ok((
        SelfUpdateRunConfig {
            checkout: Some(checkout),
            current_exe: Some(installed),
            config_dir: None,
            git_timeout: Duration::from_secs(10),
            build_timeout: Duration::from_secs(10),
        },
        after_head,
    ))
}

pub(in super::super) fn pass_options<'a>(
    planning: &'a PlanPolicy,
    wakeup: &'a WakeupPolicy,
    self_update: Option<&'a SelfUpdateRunConfig>,
) -> RunPassOptions<'a> {
    RunPassOptions {
        planning,
        cleanup: None,
        self_update,
        policy: wakeup,
        blocked_config: BlockedConfig::default(),
        blocked_scope: None,
        budget_policy: None,
    }
}
