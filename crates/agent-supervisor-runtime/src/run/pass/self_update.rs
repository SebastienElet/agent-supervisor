use std::{io::Write as _, thread, time::Duration};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::store::{RunLockAcquisition, StateStore};

use crate::{
    observations::{Observations, SelfUpdateObservation},
    run::{RunError, RunPassOutcome},
    self_update::{
        SelfUpdateLockAcquisition, SelfUpdateReport, SelfUpdateRunConfig, SelfUpdateRunner,
        SelfUpdateStatus,
    },
};

const OBSERVATION_LOCK_ATTEMPTS: usize = 20;
const OBSERVATION_LOCK_DELAY: Duration = Duration::from_millis(25);

pub(super) fn run_post_lock_self_update(
    store: &StateStore,
    now: &Timestamp,
    config: &SelfUpdateRunConfig,
    runner: Option<&dyn SelfUpdateRunner>,
    outcome: &mut RunPassOutcome,
) {
    match crate::control::is_paused(store.paths()).map_err(RunError::Store) {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            if outcome.result.is_ok() {
                outcome.result = Err(error);
            }
            return;
        }
    }
    match crate::self_update::try_acquire_lock(store.paths()) {
        Ok(SelfUpdateLockAcquisition::Busy) => {
            let report = SelfUpdateReport {
                status: SelfUpdateStatus::Skipped,
                checkout: config
                    .checkout
                    .as_ref()
                    .map(|path| path.display().to_string()),
                branch: None,
                from_commit: None,
                to_commit: None,
                binary_path: None,
                reason: Some("update_in_progress".to_owned()),
                detail: Some("another self-update is already running".to_owned()),
            };
            attach_self_update(outcome, report);
        }
        Ok(SelfUpdateLockAcquisition::Acquired(update_lock)) => {
            let report = runner.map_or_else(
                || crate::self_update::run(config),
                |runner| crate::self_update::run_with_runner(config, runner),
            );
            attach_self_update(outcome, report.clone());
            persist_self_update_observation(store, now, &report);
            if let Err(error) = update_lock.release() {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "run: could not release self-update lock: {error}"
                );
            }
        }
        Err(error) => {
            let report = SelfUpdateReport {
                status: SelfUpdateStatus::Failed,
                checkout: config
                    .checkout
                    .as_ref()
                    .map(|path| path.display().to_string()),
                branch: None,
                from_commit: None,
                to_commit: None,
                binary_path: None,
                reason: Some("lock_failed".to_owned()),
                detail: Some(format!("cannot acquire self-update lock: {error}")),
            };
            attach_self_update(outcome, report.clone());
            persist_self_update_observation(store, now, &report);
        }
    }
}

fn attach_self_update(outcome: &mut RunPassOutcome, report: SelfUpdateReport) {
    if let Ok(pass_report) = &mut outcome.result {
        pass_report.self_update = Some(report.clone());
    }
    outcome.self_update = Some(report);
}

fn persist_self_update_observation(store: &StateStore, now: &Timestamp, report: &SelfUpdateReport) {
    for attempt in 0..OBSERVATION_LOCK_ATTEMPTS {
        match store.try_acquire_run_lock() {
            Ok(RunLockAcquisition::Acquired(lock)) => {
                if let Err(error) = record_self_update(&lock, store, now, report) {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "run: could not persist self-update observations: {error}"
                    );
                }
                if let Err(error) = lock.release() {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "run: could not release run lock after self-update observation: {error}"
                    );
                }
                return;
            }
            Ok(RunLockAcquisition::Busy) if attempt + 1 < OBSERVATION_LOCK_ATTEMPTS => {
                thread::sleep(OBSERVATION_LOCK_DELAY);
            }
            Ok(RunLockAcquisition::Busy) => {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "run: could not persist self-update observations: run lock busy"
                );
                return;
            }
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "run: could not persist self-update observations: {error}"
                );
                return;
            }
        }
    }
}

fn record_self_update(
    lock: &agent_supervisor_store::store::RunLock,
    store: &StateStore,
    now: &Timestamp,
    report: &SelfUpdateReport,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut observations = Observations::load(store.paths())?;
    observations.last_self_update = Some(SelfUpdateObservation {
        at: now.clone(),
        report: report.clone(),
    });
    if let Some(pass) = observations
        .passes
        .iter_mut()
        .rev()
        .find(|pass| pass.at == *now && pass.self_update.is_none())
    {
        pass.self_update = Some(report.clone());
    }
    lock.save_observations(&observations)?;
    Ok(())
}
