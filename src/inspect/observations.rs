use std::{collections::BTreeMap, fs, io};

use serde::{Deserialize, Serialize};

use crate::{
    digest::DigestError,
    run::{RunCounters, RunError, RunReport},
    state::{PartialError, Timestamp},
    store::{RunLock, StatePaths, StateStore},
};

use super::projection::{QueueRow, Source, decision_rows, queue_rows, sources};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Observations {
    pub passes: Vec<PassObservation>,
    pub state_updated_at: Option<Timestamp>,
    pub queue: Vec<QueueRow>,
    pub sources: BTreeMap<String, Vec<Source>>,
    #[serde(default)]
    pub active_issue_sessions: Vec<crate::state::TicketKey>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PassObservation {
    pub at: Timestamp,
    pub outcome: String,
    pub errors: Vec<String>,
    pub failed_wakeup: bool,
    pub counters: Option<RunCounters>,
    pub deferred_by: Option<String>,
    #[serde(default)]
    pub events: Vec<crate::state::EventId>,
}

impl Observations {
    pub fn load(paths: &StatePaths) -> Result<Self, io::Error> {
        match fs::read(paths.state_dir().join("observations.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }
}

pub fn record_pass(
    lock: &RunLock,
    store: &StateStore,
    now: &Timestamp,
    result: &Result<RunReport, RunError>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut observations = Observations::load(store.paths())?;
    let pass = match result {
        Ok(report) => PassObservation {
            at: now.clone(),
            outcome: report.status.to_string(),
            errors: report
                .partial_errors
                .iter()
                .map(partial_error_code)
                .collect(),
            failed_wakeup: false,
            counters: Some(report.counters),
            events: report.new_events.clone(),
            deferred_by: report
                .wakeup_deferral
                .as_ref()
                .map(|deferral| deferral.reason.to_string())
                .or_else(|| {
                    report
                        .budget_deferral
                        .as_ref()
                        .map(|deferral| deferral.reason.to_string())
                }),
        },
        Err(error) => PassObservation {
            at: now.clone(),
            outcome: "failed".to_owned(),
            errors: vec![error_code(error)],
            failed_wakeup: matches!(error, RunError::WakeupDispatch { .. }),
            counters: None,
            deferred_by: None,
            events: Vec::new(),
        },
    };
    observations.passes.push(pass);
    if let Ok(report) = result {
        observations
            .active_issue_sessions
            .clone_from(&report.active_issue_sessions);
    }
    if observations.passes.len() > 20 {
        observations.passes.remove(0);
    }
    if let Some(state) = store.load_state()? {
        for decision in state.decisions().iter().chain(state.history()) {
            let source = sources(decision, &state);
            if source.iter().all(|source| source.url.is_some())
                || !observations.sources.contains_key(decision.id().as_str())
            {
                observations
                    .sources
                    .insert(decision.id().to_string(), source);
            }
        }
        observations.queue = queue_rows(&state, &decision_rows(&state, store, now, &observations)?);
        observations.state_updated_at = Some(state.updated_at().clone());
    }
    lock.save_observations(&observations)?;
    Ok(())
}

pub(super) fn partial_error_code(error: &PartialError) -> String {
    error
        .code()
        .map_or_else(|| "partial_adapter_error".to_owned(), ToString::to_string)
}

fn error_code(error: &RunError) -> String {
    match error {
        RunError::Digest(DigestError::HttpStatus { status, .. }) => format!("http_{status}"),
        RunError::Digest(DigestError::Timeout { .. }) => "network_timeout".to_owned(),
        RunError::Digest(_) => "github_adapter_failed".to_owned(),
        RunError::Linear(_) => "linear_adapter_failed".to_owned(),
        RunError::Bitbucket(_) => "bitbucket_adapter_failed".to_owned(),
        RunError::Herdr(_) => "session_snapshot_failed".to_owned(),
        RunError::WakeupDispatch { .. } => "wakeup_delivery_failed".to_owned(),
        RunError::Store(_) => "state_store_failed".to_owned(),
        RunError::Budget(_) => "budget_check_failed".to_owned(),
        RunError::ClockRegression { .. } => "clock_regression".to_owned(),
        RunError::Validation(_) | RunError::AdapterMismatch { .. } => {
            "state_validation_failed".to_owned()
        }
        RunError::InvalidConfig { .. } | RunError::SourceConfig { .. } => {
            "configuration_failed".to_owned()
        }
        RunError::InvalidJson { .. } => "serialization_failed".to_owned(),
    }
}
