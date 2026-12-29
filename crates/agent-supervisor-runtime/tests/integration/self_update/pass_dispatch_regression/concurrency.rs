use std::{error::Error, sync::atomic::Ordering};

use agent_supervisor_runtime::{
    observations::Observations,
    run::{DisabledWakeupDispatcher, RunStatus},
    self_update::{SelfUpdateLockAcquisition, SelfUpdateStatus, try_acquire_lock},
};
use agent_supervisor_store::store::{RunMode, StateStore};

use crate::runtime_support::adapter::StaticAdapter;

use super::{PassContext, SimulatedSelfUpdateRunner, TempCheckout, adapter_snapshot};

#[test]
fn successful_pass_releases_run_lock_and_concurrent_pass_skips_duplicate_self_update()
-> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("pass-concurrent-self-update")?;
    let after_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    let store = StateStore::new(repo.root_path().join("state"), RunMode::Live);
    let ctx = PassContext::new(&repo, None)?;
    ctx.seed_baseline(&store)?;

    let updater =
        SimulatedSelfUpdateRunner::new("agent-supervisor 2.0.0-unlocked", Some(store.clone()));
    let adapter = StaticAdapter::ok(adapter_snapshot("2026-12-15T14:05:00Z", Vec::new())?);
    let outcome = ctx.run_pass(
        &store,
        "2026-12-15T14:05:00Z",
        &adapter,
        &DisabledWakeupDispatcher,
        &updater,
    )?;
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

    let SelfUpdateLockAcquisition::Acquired(held_update_lock) = try_acquire_lock(store.paths())?
    else {
        return Err("self-update lock must be released after update finishes".into());
    };
    let skipped_updater = SimulatedSelfUpdateRunner::new("unused", None);
    let next_adapter = StaticAdapter::ok(adapter_snapshot("2026-12-15T14:07:00Z", Vec::new())?);
    let concurrent_outcome = ctx.run_pass(
        &store,
        "2026-12-15T14:07:00Z",
        &next_adapter,
        &DisabledWakeupDispatcher,
        &skipped_updater,
    )?;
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
