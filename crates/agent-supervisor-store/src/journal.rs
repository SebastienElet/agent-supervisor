use agent_supervisor_domain::{
    Timestamp,
    lifecycle::{IntentionKind, IntentionState},
};
use serde::{Deserialize, Serialize};

use crate::{lifecycle::LifecycleState, retention::StoreCompactionStats, store::RunMode};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PassJournalIntention {
    pub work_item_id: String,
    pub idempotency_key: String,
    pub kind: IntentionKind,
    pub fencing_token: u64,
    pub state: IntentionState,
    pub cleared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PassJournalEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_seq: Option<u64>,
    pub pass_id: String,
    pub mode: RunMode,
    pub recorded_at: Timestamp,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_updated_at: Option<Timestamp>,
    pub decisions_created: usize,
    pub decisions_obsoleted: usize,
    pub intentions_in_flight: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intentions: Vec<PassJournalIntention>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    #[serde(default)]
    pub compaction: StoreCompactionStats,
}

impl PassJournalEntry {
    #[must_use]
    pub fn snapshot_intentions(lifecycles: &LifecycleState) -> Vec<PassJournalIntention> {
        lifecycles
            .outbox()
            .iter()
            .filter(|entry| entry.is_in_flight())
            .map(|entry| PassJournalIntention {
                work_item_id: entry.work_item_id.to_string(),
                idempotency_key: entry.idempotency_key.to_string(),
                kind: entry.kind,
                fencing_token: entry.fencing_token.get(),
                state: entry.state.clone(),
                cleared: entry.cleared,
            })
            .collect()
    }
}
