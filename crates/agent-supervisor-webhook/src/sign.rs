use std::fmt::Write as _;

use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::{sha256, store::DecisionId};

use super::WebhookSecret;

pub const HEADER_SIGNATURE: &str = "X-Hub-Signature-256";
pub const SIGNATURE_PREFIX: &str = "sha256=";

const SHA256_BLOCK_BYTES: usize = 64;
const DELIVERY_ID_DIGEST_BYTES: usize = 16;

/// Computes GitHub's `X-Hub-Signature-256` header (`sha256=<hex>`) over the raw body.
#[must_use]
pub fn sign_payload(secret: &WebhookSecret, body: &[u8]) -> String {
    let mac = hmac_sha256(secret.as_bytes(), body);
    let mut out = String::with_capacity(SIGNATURE_PREFIX.len() + 64);
    out.push_str(SIGNATURE_PREFIX);
    for byte in mac {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Verifies GitHub's `X-Hub-Signature-256` header against the raw body.
#[must_use]
pub fn verify_signature(secret: &WebhookSecret, body: &[u8], signature_header: &str) -> bool {
    let Some(hex_tag) = signature_header.strip_prefix(SIGNATURE_PREFIX) else {
        return false;
    };
    let Some(provided) = decode_hex_32(hex_tag) else {
        return false;
    };
    let expected = hmac_sha256(secret.as_bytes(), body);
    constant_time_eq(&expected, &provided)
}

/// Derives a deterministic metadata-only delivery identifier from the evaluation timestamp and
/// sorted decision identifiers.
#[must_use]
pub fn derive_delivery_id(evaluated_at: &Timestamp, decision_ids: &[&DecisionId]) -> String {
    let mut sorted: Vec<&str> = decision_ids.iter().map(|id| id.as_str()).collect();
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

/// Computes RFC 2104 HMAC-SHA256.
#[must_use]
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0_u8; SHA256_BLOCK_BYTES];
    if key.len() > SHA256_BLOCK_BYTES {
        let hashed = sha256(key);
        for (dst, src) in key_block.iter_mut().zip(hashed) {
            *dst = src;
        }
    } else {
        for (dst, &src) in key_block.iter_mut().zip(key) {
            *dst = src;
        }
    }

    let mut inner = Vec::with_capacity(SHA256_BLOCK_BYTES + message.len());
    for byte in key_block {
        inner.push(byte ^ 0x36);
    }
    inner.extend_from_slice(message);
    let inner_hash = sha256(&inner);

    let mut outer = [0_u8; SHA256_BLOCK_BYTES + 32];
    for (slot, byte) in outer.iter_mut().zip(key_block) {
        *slot = byte ^ 0x5c;
    }
    for (slot, byte) in outer.iter_mut().skip(SHA256_BLOCK_BYTES).zip(inner_hash) {
        *slot = byte;
    }
    sha256(&outer)
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut diff: u8 = 0;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0_u8; 32];
    for (slot, pair) in out.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        let high = decode_hex_nibble(pair[0])?;
        let low = decode_hex_nibble(pair[1])?;
        *slot = (high << 4) | low;
    }
    Some(out)
}

const fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt::Write as _;

    use super::{WebhookSecret, hmac_sha256, sign_payload, verify_signature};

    #[test]
    fn sign_payload_matches_github_hmac_sha256_test_vector() -> Result<(), Box<dyn Error>> {
        let secret = WebhookSecret::parse("It's a Secret to Everybody")?;
        let sig = sign_payload(&secret, b"Hello, World!");
        assert_eq!(
            sig,
            "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17"
        );
        assert!(verify_signature(&secret, b"Hello, World!", &sig));
        assert!(!verify_signature(&secret, b"Tampered", &sig));
        Ok(())
    }

    fn hex(bytes: [u8; 32]) -> String {
        let mut out = String::with_capacity(64);
        for b in bytes {
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_test_vectors() {
        assert_eq!(
            hex(hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex(hmac_sha256(&[0xaa; 20], &[0xdd; 50])),
            "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
        );
        assert_eq!(
            hex(hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }
}
