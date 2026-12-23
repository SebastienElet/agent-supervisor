mod classify;
mod reconcile;

use std::{collections::BTreeMap, path::PathBuf};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    session_events::{
        SessionEventConfig, SpoolContent, StoredSessionEvent, acknowledge_spool, read_spool,
    },
    store::{MachineState, StatePaths},
};
use serde::{Deserialize, Serialize};

use crate::plan::PlanPolicy;

use super::RunError;
use reconcile::{reconcile_record, refresh_existing_sessions};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionEventsPassReport {
    pub ingested: usize,
    pub duplicate: usize,
    pub late: usize,
    pub stale_attempt: usize,
    pub malformed: usize,
    pub evicted: usize,
    pub reconciled: Vec<StoredSessionEvent>,
}

#[derive(Debug, Default)]
pub(super) struct PreparedSessionEvents {
    pub consumed: Vec<PathBuf>,
    pub report: Option<SessionEventsPassReport>,
}

pub(super) fn ingest_and_reconcile(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    paths: &StatePaths,
    now: &Timestamp,
    config: SessionEventConfig,
    policy: &PlanPolicy,
    pre_prune_pools: &BTreeMap<String, (String, String)>,
) -> Result<PreparedSessionEvents, RunError> {
    config.validate().map_err(RunError::Store)?;
    if !config.enabled {
        return Ok(PreparedSessionEvents::default());
    }

    let entries = read_spool(paths).map_err(RunError::Store)?;
    let mut consumed = Vec::with_capacity(entries.len());
    let mut valid_records = Vec::new();
    let mut malformed: usize = 0;

    for entry in entries {
        consumed.push(entry.path);
        match entry.content {
            SpoolContent::Valid(record) => valid_records.push(record),
            SpoolContent::Malformed { .. } => {
                malformed = malformed.saturating_add(1);
            }
        }
    }

    valid_records.sort_by(|a, b| {
        a.timestamp()
            .cmp(b.timestamp())
            .then_with(|| a.attempt().cmp(&b.attempt()))
            .then_with(|| a.event_id().cmp(b.event_id()))
    });

    let mut report = SessionEventsPassReport {
        malformed,
        ..SessionEventsPassReport::default()
    };
    state.planning_mut().session_events.counters.malformed = state
        .planning()
        .session_events
        .counters
        .malformed
        .saturating_add(u64::try_from(malformed).unwrap_or(u64::MAX));

    for record in &valid_records {
        reconcile_record(
            state,
            herdr,
            record,
            now,
            policy,
            pre_prune_pools,
            &mut report,
        )?;
    }

    refresh_existing_sessions(state, herdr);

    let evicted = if state.planning().session_events.is_empty() {
        0
    } else {
        state
            .planning_mut()
            .session_events
            .enforce_retention(now, config)
    };
    report.evicted = evicted;

    let any_activity = !consumed.is_empty() || evicted > 0;
    Ok(PreparedSessionEvents {
        consumed,
        report: any_activity.then_some(report),
    })
}

pub(super) fn acknowledge_after_commit(
    paths: &StatePaths,
    consumed: &[PathBuf],
    config: SessionEventConfig,
) -> Result<(), RunError> {
    if !config.enabled {
        return Ok(());
    }
    acknowledge_spool(paths, consumed).map_err(RunError::Store)
}
