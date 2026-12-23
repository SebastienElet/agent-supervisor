use crate::store::{DecisionId, DecisionKind, StoreError};
use agent_supervisor_domain::{EventId, sha256};

const DIGEST_HEX_BYTES: usize = 16;

/// Derives a deterministic, filename-safe [`DecisionId`] from a decision kind and its sorted
/// canonical [`EventId`] set.
///
/// # Errors
/// Returns [`StoreError`] if the derived identifier fails [`DecisionId`] validation.
pub fn derive_decision_id(
    kind: &DecisionKind,
    event_ids: &[EventId],
) -> Result<DecisionId, StoreError> {
    let mut canonical: Vec<String> = event_ids.iter().map(ToString::to_string).collect();
    canonical.sort();
    canonical.dedup();

    let mut payload = Vec::new();
    payload.extend_from_slice(kind.as_str().as_bytes());
    payload.push(0);
    for event in canonical {
        payload.extend_from_slice(event.as_bytes());
        payload.push(b'\n');
    }

    let digest = sha256(&payload);
    let mut id = String::with_capacity(kind.as_str().len() + 1 + DIGEST_HEX_BYTES * 2);
    id.push_str(kind.as_str());
    id.push('-');
    for byte in digest.iter().take(DIGEST_HEX_BYTES) {
        use std::fmt::Write as _;
        let _ = write!(id, "{byte:02x}");
    }
    DecisionId::parse(id)
}
