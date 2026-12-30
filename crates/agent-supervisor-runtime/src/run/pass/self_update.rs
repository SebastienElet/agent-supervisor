use std::{io::Write as _, thread, time::Duration};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::store::{RunLockAcquisition, StateStore};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    observations::{Observations, SelfUpdateFailureAlert, SelfUpdateObservation},
    run::{RunError, RunPassOutcome, WakeupDispatcher},
    self_update::{
        SelfUpdateLockAcquisition, SelfUpdateReport, SelfUpdateRunConfig, SelfUpdateRunner,
        SelfUpdateStatus,
    },
};

const OBSERVATION_LOCK_ATTEMPTS: usize = 20;
const OBSERVATION_LOCK_DELAY: Duration = Duration::from_millis(25);
const CONFIG_VALIDATION_FAILED: &str = "config_validation_failed";

pub(super) fn run_post_lock_self_update(
    store: &StateStore,
    now: &Timestamp,
    config: &SelfUpdateRunConfig,
    dispatcher: &dyn WakeupDispatcher,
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
            let pending_alert = persist_self_update_observation(store, now, &report);
            if let Some(alert) = pending_alert {
                notify_self_update_failure(store, now, dispatcher, &report, alert, outcome);
            }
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
            let _ = persist_self_update_observation(store, now, &report);
        }
    }
}

fn attach_self_update(outcome: &mut RunPassOutcome, report: SelfUpdateReport) {
    if let Ok(pass_report) = &mut outcome.result {
        pass_report.self_update = Some(report.clone());
    }
    outcome.self_update = Some(report);
}

fn config_validation_alert(report: &SelfUpdateReport) -> Option<SelfUpdateFailureAlert> {
    (report.status == SelfUpdateStatus::Failed
        && report.reason.as_deref() == Some(CONFIG_VALIDATION_FAILED))
    .then(|| SelfUpdateFailureAlert {
        reason: CONFIG_VALIDATION_FAILED.to_owned(),
        detail: report.detail.clone(),
    })
}

fn notify_self_update_failure(
    store: &StateStore,
    now: &Timestamp,
    dispatcher: &dyn WakeupDispatcher,
    report: &SelfUpdateReport,
    alert: SelfUpdateFailureAlert,
    outcome: &mut RunPassOutcome,
) {
    match dispatcher.dispatch_self_update_failure(now, report) {
        Ok(Some(receipt)) => {
            if let Ok(pass_report) = &mut outcome.result {
                pass_report.webhook_deliveries.push(receipt.clone());
            }
            record_self_update_webhook(store, now, alert, receipt);
        }
        Ok(None) => {}
        Err(error) => {
            let _ = writeln!(
                std::io::stderr().lock(),
                "run: could not send self-update failure webhook: {error}"
            );
        }
    }
}

fn persist_self_update_observation(
    store: &StateStore,
    now: &Timestamp,
    report: &SelfUpdateReport,
) -> Option<SelfUpdateFailureAlert> {
    with_observation_lock(store, |observations| {
        if observations
            .last_self_update
            .as_ref()
            .is_none_or(|previous| previous.report != *report)
        {
            observations.last_self_update = Some(SelfUpdateObservation {
                at: now.clone(),
                report: report.clone(),
            });
        }
        if matches!(
            report.status,
            SelfUpdateStatus::Updated | SelfUpdateStatus::UpToDate
        ) {
            observations.reported_self_update_failure = None;
        }
        if let Some(pass) = observations
            .passes
            .iter_mut()
            .rev()
            .find(|pass| pass.at == *now && pass.self_update.is_none())
        {
            pass.self_update = Some(report.clone());
        }
        config_validation_alert(report)
            .filter(|alert| observations.reported_self_update_failure.as_ref() != Some(alert))
    })
    .flatten()
}

fn record_self_update_webhook(
    store: &StateStore,
    now: &Timestamp,
    alert: SelfUpdateFailureAlert,
    receipt: WebhookDelivery,
) {
    let _ = with_observation_lock(store, |observations| {
        observations.reported_self_update_failure = Some(alert);
        if let Some(pass) = observations
            .passes
            .iter_mut()
            .rev()
            .find(|pass| pass.at == *now)
        {
            pass.webhook_deliveries.push(receipt);
        }
    });
}

fn with_observation_lock<T>(
    store: &StateStore,
    update: impl FnOnce(&mut Observations) -> T,
) -> Option<T> {
    for attempt in 0..OBSERVATION_LOCK_ATTEMPTS {
        match store.try_acquire_run_lock() {
            Ok(RunLockAcquisition::Acquired(lock)) => {
                let result = match Observations::load(store.paths()) {
                    Ok(mut observations) => {
                        let value = update(&mut observations);
                        match lock.save_observations(&observations) {
                            Ok(()) => Some(value),
                            Err(error) => {
                                let _ = writeln!(
                                    std::io::stderr().lock(),
                                    "run: could not persist self-update observations: {error}"
                                );
                                None
                            }
                        }
                    }
                    Err(error) => {
                        let _ = writeln!(
                            std::io::stderr().lock(),
                            "run: could not persist self-update observations: {error}"
                        );
                        None
                    }
                };
                if let Err(error) = lock.release() {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "run: could not release run lock after self-update observation: {error}"
                    );
                }
                return result;
            }
            Ok(RunLockAcquisition::Busy) if attempt + 1 < OBSERVATION_LOCK_ATTEMPTS => {
                thread::sleep(OBSERVATION_LOCK_DELAY);
            }
            Ok(RunLockAcquisition::Busy) => {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "run: could not persist self-update observations: run lock busy"
                );
                return None;
            }
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "run: could not persist self-update observations: {error}"
                );
                return None;
            }
        }
    }
    None
}
