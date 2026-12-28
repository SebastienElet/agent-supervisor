use std::fmt::Write as _;

use agent_supervisor_domain::{Timestamp, sha256};

const DELIVERY_ID_DIGEST_BYTES: usize = 16;

/// Derives a deterministic metadata-only delivery identifier from the evaluation timestamp and
/// sorted decision identifiers.
#[must_use]
pub fn derive_delivery_id(evaluated_at: &Timestamp, decision_ids: &[&str]) -> String {
    let mut sorted: Vec<&str> = decision_ids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut payload = Vec::new();
    payload.extend_from_slice(evaluated_at.as_str().as_bytes());
    payload.push(0);
    for id in sorted {
        payload.extend_from_slice(id.as_bytes());
        payload.push(b'\n');
    }

    let digest = sha256(&payload);
    let mut out = String::with_capacity(3 + DELIVERY_ID_DIGEST_BYTES * 2);
    out.push_str("wh-");
    for byte in digest.iter().take(DELIVERY_ID_DIGEST_BYTES) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
