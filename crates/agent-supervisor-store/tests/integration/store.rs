use std::{
    env,
    error::Error,
    ffi::OsStr,
    fs,
    io::{self, BufReader, Read},
    path::PathBuf,
    process::Command,
    thread,
    time::Duration,
};

use agent_supervisor_domain::{AdapterId, NonEmptyText, Timestamp};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunLockAcquisition,
    RunMode, STATE_SCHEMA_VERSION, StateStore, StoreError, default_state_root, resolve_state_root,
};
use serde_json::{Value, json};

pub(crate) use crate::store_support::*;

mod concurrency;
mod control_markers;
mod crash_recovery;
mod lifecycle;
mod lifecycle_delivery;
mod lifecycle_errors;
mod lifecycle_serde;
mod paths;
mod persistence;
mod review_continuation;
mod schema_compat;
mod state_dir_persistence;

fn helper_store_for_role(role: &str) -> Result<Option<(StateStore, RunMode)>, Box<dyn Error>> {
    if env::var(HELPER_ROLE_ENV).ok().as_deref() != Some(role) {
        return Ok(None);
    }
    let root = PathBuf::from(env::var(HELPER_ROOT_ENV)?);
    let mode = parse_mode_env()?;
    Ok(Some((StateStore::new(root, mode), mode)))
}

#[test]
fn helper_print_default_root() -> Result<(), Box<dyn Error>> {
    if env::var(HELPER_ROLE_ENV).ok().as_deref() != Some("print_default_root") {
        return Ok(());
    }
    let root = default_state_root()?;
    emit_marker(&format!("ROOT:{}", root.display()))
}

#[test]
fn helper_hold_lock_and_save() -> Result<(), Box<dyn Error>> {
    let Some((store, mode)) = helper_store_for_role("hold_lock")? else {
        return Ok(());
    };
    let lock = acquire_lock(&store)?;
    let mut state = MachineState::empty(mode, ts("2026-12-15T14:00:00Z")?);
    state.insert_pending_decision(sample_decision("holder-decision", "2026-12-15T14:00:00Z")?)?;
    lock.save_state(&state)?;

    emit_marker(&format!("LOCKED:{}", std::process::id()))?;

    let mut sink = Vec::new();
    let _ = io::stdin().read_to_end(&mut sink)?;
    lock.release()?;
    Ok(())
}

#[test]
fn helper_try_concurrent_run() -> Result<(), Box<dyn Error>> {
    let Some((store, mode)) = helper_store_for_role("try_run")? else {
        return Ok(());
    };
    match store.try_acquire_run_lock()? {
        RunLockAcquisition::Busy => {
            emit_marker("BUSY")?;
        }
        RunLockAcquisition::Acquired(lock) => {
            let mut state = MachineState::empty(mode, ts("2026-12-15T14:05:00Z")?);
            state.insert_pending_decision(sample_decision(
                "concurrent-runner",
                "2026-12-15T14:05:00Z",
            )?)?;
            lock.save_state(&state)?;
            lock.release()?;
            emit_marker("ACQUIRED")?;
        }
    }
    Ok(())
}

#[test]
fn helper_stage_and_wait_for_kill() -> Result<(), Box<dyn Error>> {
    let Some((store, mode)) = helper_store_for_role("stage_then_wait")? else {
        return Ok(());
    };
    let lock = acquire_lock(&store)?;
    let next_state = sample_large_state(mode, "2026-12-15T14:05:00Z", "interrupted", 10)?;
    let staged = lock.stage_state(&next_state)?;
    emit_marker(&format!("STAGED:{}", staged.database_path().display()))?;

    let mut sink = Vec::new();
    let _ = io::stdin().read_to_end(&mut sink)?;
    staged.abort()?;
    lock.release()?;
    Ok(())
}

#[test]
fn helper_continuous_atomic_writer() -> Result<(), Box<dyn Error>> {
    let Some((store, mode)) = helper_store_for_role("write_loop")? else {
        return Ok(());
    };
    let lock = acquire_lock(&store)?;
    let state_a = sample_large_state(mode, "2026-12-15T14:20:00Z", "loop-a", 120)?;
    let state_b = sample_large_state(mode, "2026-12-15T14:21:00Z", "loop-b", 120)?;

    lock.save_state(&state_a)?;
    emit_marker("WRITING")?;

    let mut flip = true;
    for _ in 0..5_000_u32 {
        if flip {
            lock.save_state(&state_b)?;
        } else {
            lock.save_state(&state_a)?;
        }
        flip = !flip;
    }

    lock.release()?;
    Ok(())
}
