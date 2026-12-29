use std::{error::Error, fs, path::PathBuf, sync::atomic::Ordering};

use agent_supervisor_runtime::{
    inspection::read_snapshot_at, observations::Observations, run::RunError,
    self_update::SelfUpdateStatus,
};
use agent_supervisor_store::store::{RunLockAcquisition, RunMode, StateStore};

use crate::runtime_support::adapter::StaticAdapter;

use super::{
    FailingWakeupDispatcher, PassContext, SimulatedSelfUpdateRunner, TempCheckout,
    adapter_snapshot, new_comment,
};

struct InstalledFixture {
    repo: TempCheckout,
    before_head: String,
    remote_head: String,
    installed: PathBuf,
    previous_bytes: Vec<u8>,
    store: StateStore,
    ctx: PassContext,
}

impl InstalledFixture {
    fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let repo = TempCheckout::new(name)?;
        let before_head = repo.checkout_head()?;
        let remote_head =
            repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
        let installed = repo.root_path().join("installed-agent-supervisor");
        fs::copy(repo.binary_path(), &installed)?;
        let previous_bytes = fs::read(&installed)?;
        let store = StateStore::new(repo.root_path().join("state"), RunMode::Live);
        let ctx = PassContext::new(&repo, Some(installed.clone()))?;
        ctx.seed_baseline(&store)?;
        Ok(Self {
            repo,
            before_head,
            remote_head,
            installed,
            previous_bytes,
            store,
            ctx,
        })
    }

    fn run_failing_comment_pass(
        &self,
        comment_id: &str,
        error_message: &'static str,
        updater: &SimulatedSelfUpdateRunner,
    ) -> Result<agent_supervisor_runtime::run::RunPassOutcome, Box<dyn Error>> {
        let adapter = StaticAdapter::ok(adapter_snapshot(
            "2026-12-15T14:05:00Z",
            vec![new_comment(comment_id, "2026-12-15T14:04:00Z")?],
        )?);
        let dispatcher = FailingWakeupDispatcher::dispatch_error(error_message);
        self.ctx.run_pass(
            &self.store,
            "2026-12-15T14:05:00Z",
            &adapter,
            &dispatcher,
            updater,
        )
    }
}

#[test]
fn wakeup_dispatch_error_runs_simulated_self_update_outside_run_lock_and_records_observations()
-> Result<(), Box<dyn Error>> {
    let fixture = InstalledFixture::new("pass-dispatch-failure")?;
    let updater = SimulatedSelfUpdateRunner::new(
        "agent-supervisor 2.0.0-simulated",
        Some(fixture.store.clone()),
    );
    let outcome =
        fixture.run_failing_comment_pass("c-fail-1", "simulated wakeup dispatch boom", &updater)?;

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
    assert_eq!(
        update.to_commit.as_deref(),
        Some(fixture.remote_head.as_str())
    );
    assert_eq!(fixture.repo.checkout_head()?, fixture.remote_head);
    assert_eq!(
        String::from_utf8(fs::read(&fixture.installed)?)?.trim(),
        "#!/bin/sh\necho 'agent-supervisor 2.0.0-simulated'"
    );
    let backup = fixture.installed.with_added_extension("self-update-backup");
    assert_eq!(fs::read(&backup)?, fixture.previous_bytes);

    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("run lock must be released after failed pass".into());
    };
    lock.release()?;

    let observations = Observations::load(fixture.store.paths())?;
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

    let snapshot = read_snapshot_at(&fixture.store, Some("2026-12-15T14:06:00Z"))?;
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
    let fixture = InstalledFixture::new("pass-dispatch-install-guard")?;
    let blocking_backup = fixture.installed.with_added_extension("self-update-backup");
    fs::create_dir(&blocking_backup)?;

    let updater = SimulatedSelfUpdateRunner::new("agent-supervisor 2.0.0-blocked", None);
    let outcome = fixture.run_failing_comment_pass(
        "c-fail-guard",
        "dispatch failed before install",
        &updater,
    )?;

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
    assert_eq!(
        update.to_commit.as_deref(),
        Some(fixture.remote_head.as_str())
    );
    assert_eq!(fixture.repo.checkout_head()?, fixture.before_head);
    assert_eq!(fs::read(&fixture.installed)?, fixture.previous_bytes);
    assert!(
        !fixture
            .installed
            .with_added_extension(format!("self-update-{}", std::process::id()))
            .exists()
    );

    let observations = Observations::load(fixture.store.paths())?;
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
