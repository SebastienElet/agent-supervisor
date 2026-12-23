use super::{
    DIGEST_HEX_BYTES, KIND_DECLARED_BLOCKED, ProgressSnapshot, RunError, WorkKey, WorkObservation,
    sha256,
};
use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

pub(super) fn index_observations(
    observations: Vec<WorkObservation>,
) -> Result<BTreeMap<WorkKey, WorkObservation>, RunError> {
    let mut indexed = BTreeMap::new();
    for obs in observations {
        if obs.progress.herdr.is_none() && obs.progress.pr.is_none() {
            return Err(RunError::InvalidConfig {
                reason: "work observation must contain at least one progress signal",
            });
        }
        if obs.anchor_events.is_empty() {
            return Err(RunError::InvalidConfig {
                reason: "work observation must reference at least one anchor event",
            });
        }
        if indexed.insert(obs.key.clone(), obs).is_some() {
            return Err(RunError::InvalidConfig {
                reason: "duplicate work key in observations",
            });
        }
    }
    Ok(indexed)
}

pub(super) fn build_blocked_decision(
    key: &WorkKey,
    last_progress_at: &Timestamp,
    progress: &ProgressSnapshot,
    threshold: Duration,
    mut anchor_events: Vec<EventId>,
    now: &Timestamp,
) -> Result<DecisionRecord, RunError> {
    anchor_events.sort();
    anchor_events.dedup();
    let kind = DecisionKind::parse(KIND_DECLARED_BLOCKED).map_err(RunError::Store)?;
    let id = derive_blocked_decision_id(&kind, key, last_progress_at, progress, threshold)?;
    let summary_raw = if progress
        .herdr
        .as_ref()
        .is_some_and(|agent| agent.status == AgentStatus::Blocked)
    {
        format!("Herdr reports work item `{key}` blocked; human input is required")
    } else {
        format!(
            "Work item `{key}` has made no progress since {last_progress_at} (threshold {}s)",
            threshold.as_secs()
        )
    };
    let summary = NonEmptyText::parse(summary_raw).map_err(RunError::Validation)?;
    DecisionRecord::new_pending(id, kind, anchor_events, summary, now.clone())
        .map_err(RunError::Store)
}

fn derive_blocked_decision_id(
    kind: &DecisionKind,
    key: &WorkKey,
    last_progress_at: &Timestamp,
    progress: &ProgressSnapshot,
    threshold: Duration,
) -> Result<DecisionId, RunError> {
    let progress_json = serde_json::to_vec(progress).map_err(|err| RunError::InvalidJson {
        message: format!("failed to serialize progress snapshot: {err}"),
    })?;
    let mut payload = Vec::new();
    payload.extend_from_slice(kind.as_str().as_bytes());
    payload.push(0);
    payload.extend_from_slice(key.to_string().as_bytes());
    payload.push(0);
    payload.extend_from_slice(last_progress_at.as_str().as_bytes());
    payload.push(0);
    payload.extend_from_slice(&threshold.as_secs().to_be_bytes());
    payload.extend_from_slice(&threshold.subsec_nanos().to_be_bytes());
    payload.push(0);
    payload.extend_from_slice(&progress_json);

    let digest = sha256(&payload);
    let mut id = String::with_capacity(kind.as_str().len() + 1 + DIGEST_HEX_BYTES * 2);
    id.push_str(kind.as_str());
    id.push('-');
    for byte in digest.iter().take(DIGEST_HEX_BYTES) {
        let _ = write!(id, "{byte:02x}");
    }
    DecisionId::parse(id).map_err(RunError::Store)
}
