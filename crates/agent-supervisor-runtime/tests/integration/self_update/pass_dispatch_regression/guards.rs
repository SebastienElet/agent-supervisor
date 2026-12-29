use std::error::Error;

use agent_supervisor_runtime::run::{RunError, RunStatus};
use agent_supervisor_store::{
    control,
    store::{RunLockAcquisition, RunMode, StateStore},
};

use crate::runtime_support::adapter::StaticAdapter;

use super::{
    FailingWakeupDispatcher, PassContext, SimulatedSelfUpdateRunner, TempCheckout,
    adapter_snapshot, new_comment,
};

#[test]
fn pause_dry_run_and_lock_guards_block_self_update_even_with_failing_dispatch()
-> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("pass-guards")?;
    let before_head = repo.checkout_head()?;
    let _remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;

    let ctx = PassContext::new(&repo, None)?;
    let adapter = StaticAdapter::ok(adapter_snapshot(
        "2026-12-15T14:05:00Z",
        vec![new_comment("c-guard", "2026-12-15T14:04:00Z")?],
    )?);

    let paused_store = StateStore::new(repo.root_path().join("state-paused"), RunMode::Live);
    ctx.seed_baseline(&paused_store)?;
    control::set_paused(paused_store.paths(), true)?;
    let paused_updater = SimulatedSelfUpdateRunner::new("unused", None);
    let paused_outcome = ctx.run_pass(
        &paused_store,
        "2026-12-15T14:05:00Z",
        &adapter,
        &FailingWakeupDispatcher::dispatch_error("must not dispatch while paused"),
        &paused_updater,
    )?;
    assert_eq!(paused_outcome.result?.status, RunStatus::Paused);
    assert_eq!(paused_outcome.self_update, None);
    assert_eq!(paused_updater.total_calls(), 0);

    let mid_pause_store = StateStore::new(repo.root_path().join("state-mid-pause"), RunMode::Live);
    ctx.seed_baseline(&mid_pause_store)?;
    let mid_pause_updater = SimulatedSelfUpdateRunner::new("unused", None);
    let mid_pause_dispatcher = FailingWakeupDispatcher {
        message: "paused mid-pass",
        pause_on_dispatch: Some(mid_pause_store.clone()),
        fail_on_recover: false,
    };
    let mid_pause_outcome = ctx.run_pass(
        &mid_pause_store,
        "2026-12-15T14:05:00Z",
        &adapter,
        &mid_pause_dispatcher,
        &mid_pause_updater,
    )?;
    assert!(matches!(
        &mid_pause_outcome.result,
        Err(RunError::WakeupDispatch { message }) if message == "paused mid-pass"
    ));
    assert_eq!(mid_pause_outcome.self_update, None);
    assert_eq!(mid_pause_updater.total_calls(), 0);

    let dry_store = StateStore::new(repo.root_path().join("state-dry"), RunMode::DryRun);
    ctx.seed_baseline(&dry_store)?;
    let dry_updater = SimulatedSelfUpdateRunner::new("unused", None);
    let dry_outcome = ctx.run_pass(
        &dry_store,
        "2026-12-15T14:05:00Z",
        &adapter,
        &FailingWakeupDispatcher {
            message: "dry-run dispatch error",
            pause_on_dispatch: None,
            fail_on_recover: true,
        },
        &dry_updater,
    )?;
    assert_eq!(dry_outcome.result?.status, RunStatus::Evaluated);
    assert_eq!(dry_outcome.self_update, None);
    assert_eq!(dry_updater.total_calls(), 0);

    let locked_store = StateStore::new(repo.root_path().join("state-locked"), RunMode::Live);
    ctx.seed_baseline(&locked_store)?;
    let RunLockAcquisition::Acquired(held_lock) = locked_store.try_acquire_run_lock()? else {
        return Err("expected to acquire test lock".into());
    };
    let locked_updater = SimulatedSelfUpdateRunner::new("unused", None);
    let locked_outcome = ctx.run_pass(
        &locked_store,
        "2026-12-15T14:05:00Z",
        &adapter,
        &FailingWakeupDispatcher::dispatch_error("must not dispatch while locked"),
        &locked_updater,
    )?;
    held_lock.release()?;
    assert_eq!(locked_outcome.result?.status, RunStatus::LockedBusy);
    assert_eq!(locked_outcome.self_update, None);
    assert_eq!(locked_updater.total_calls(), 0);

    assert_eq!(repo.checkout_head()?, before_head);
    Ok(())
}
