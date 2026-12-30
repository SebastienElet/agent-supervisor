use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use agent_supervisor_domain::{AdapterResult, Comment, RepositoryId, Timestamp};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy};
use agent_supervisor_process::command::CommandOutput;
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{
        BlockedConfig, DisabledWakeupDispatcher, RunError, RunPassOptions, RunPassOutcome,
        RunStatus, WakeupBatch, WakeupDispatcher, WakeupOutcome,
        execute_run_pass_with_self_update_runner,
    },
    self_update::{SelfUpdateLockAcquisition, SelfUpdateRunConfig, SelfUpdateRunner},
};
use agent_supervisor_store::{
    control,
    store::{MachineState, RunLock, RunLockAcquisition, StateStore},
};

use crate::runtime_support::{
    adapter::{StaticAdapter, github_adapter},
    codexbar::StubCodexbar,
    fixtures::{PrBuilder, comment},
    herdr::StaticHerdr,
    ts,
};

use super::checkout::{TempCheckout, TestGitRunner};

mod concurrency;
mod dispatch_failure;
mod guards;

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
    observed_lock_busy: AtomicBool,
    observed_update_lock_busy: AtomicBool,
    git_calls: AtomicUsize,
    build_calls: AtomicUsize,
    verify_calls: AtomicUsize,
}

impl SimulatedSelfUpdateRunner {
    fn new(version_banner: &str, lock_probe: Option<StateStore>) -> Self {
        Self {
            version_banner: version_banner.to_owned(),
            lock_probe,
            observed_lock_busy: AtomicBool::new(false),
            observed_update_lock_busy: AtomicBool::new(false),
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
                Ok(SelfUpdateLockAcquisition::Busy)
            );
            self.observed_update_lock_busy
                .store(update_busy, Ordering::SeqCst);
        }
        let release_dir = root.join("target").join("release");
        fs::create_dir_all(&release_dir).map_err(|error| error.to_string())?;
        let binary = release_dir.join(format!("agent-supervisor{}", std::env::consts::EXE_SUFFIX));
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

    fn validate_config(&self, _binary: &Path, _config_dir: &Path) -> Result<(), String> {
        Ok(())
    }
}

struct PassContext {
    herdr: StaticHerdr,
    planning: PlanPolicy,
    wakeup: WakeupPolicy,
    self_update_cfg: SelfUpdateRunConfig,
}

impl PassContext {
    fn new(repo: &TempCheckout, current_exe: Option<PathBuf>) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            herdr: StaticHerdr::ok()?,
            planning: trusted_planning()?,
            wakeup: WakeupPolicy::default(),
            self_update_cfg: SelfUpdateRunConfig {
                checkout: Some(repo.checkout.clone()),
                current_exe,
                config_dir: None,
                git_timeout: Duration::from_secs(30),
                build_timeout: Duration::from_secs(30),
            },
        })
    }

    fn seed_baseline(&self, store: &StateStore) -> Result<(), Box<dyn Error>> {
        let baseline_adapter =
            StaticAdapter::ok(adapter_snapshot("2026-12-15T14:00:00Z", Vec::new())?);
        let baseline = execute_run_pass_with_self_update_runner(
            store,
            ts("2026-12-15T14:00:00Z")?,
            &self.herdr,
            &[&baseline_adapter],
            &StubCodexbar::codex_eligible(),
            &DisabledWakeupDispatcher,
            None,
            pass_options(&self.planning, &self.wakeup, None),
        );
        assert_eq!(baseline.result?.status, RunStatus::BaselineInitialized);
        Ok(())
    }

    fn run_pass(
        &self,
        store: &StateStore,
        at: &str,
        adapter: &StaticAdapter,
        dispatcher: &dyn WakeupDispatcher,
        updater: &SimulatedSelfUpdateRunner,
    ) -> Result<RunPassOutcome, Box<dyn Error>> {
        Ok(execute_run_pass_with_self_update_runner(
            store,
            ts(at)?,
            &self.herdr,
            &[adapter],
            &StubCodexbar::codex_eligible(),
            dispatcher,
            Some(updater),
            pass_options(&self.planning, &self.wakeup, Some(&self.self_update_cfg)),
        ))
    }
}

fn adapter_snapshot(
    collected_at: &str,
    comments: Vec<Comment>,
) -> Result<AdapterResult, Box<dyn Error>> {
    let at = ts(collected_at)?;
    let mut builder = PrBuilder::open(41, '1', at.clone())
        .title("Fix dispatch")
        .author("alice");
    for item in comments {
        builder = builder.comment(item);
    }
    github_adapter(&at, vec![builder.build()?], Vec::new(), Vec::new())
}

fn new_comment(id: &str, at: &str) -> Result<Comment, Box<dyn Error>> {
    comment(id, "bob", &ts(at)?)
}

fn pass_options<'a>(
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
