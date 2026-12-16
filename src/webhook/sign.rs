use std::fmt::Write as _;

use crate::{state::Timestamp, store::DecisionId};

use super::WebhookSecret;

pub const HEADER_SIGNATURE: &str = "X-Supervisor-Signature";
pub const HEADER_TIMESTAMP: &str = "X-Supervisor-Timestamp";
pub const HEADER_DELIVERY_ID: &str = "X-Supervisor-Delivery-Id";
pub const SIGNATURE_PREFIX: &str = "sha256=";

const SHA256_BLOCK_BYTES: usize = 64;
const DELIVERY_ID_DIGEST_BYTES: usize = 16;

const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

const INITIAL_HASH: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// Computes the `X-Supervisor-Signature` header value (`sha256=<hex>`) over
/// `<timestamp>.<body>` using HMAC-SHA256.
#[must_use]
pub fn sign_payload(secret: &WebhookSecret, timestamp: &Timestamp, body: &[u8]) -> String {
    let mut signed_input = Vec::with_capacity(timestamp.as_str().len() + 1 + body.len());
    signed_input.extend_from_slice(timestamp.as_str().as_bytes());
    signed_input.push(b'.');
    signed_input.extend_from_slice(body);
    let mac = hmac_sha256(secret.as_bytes(), &signed_input);
    let mut out = String::with_capacity(SIGNATURE_PREFIX.len() + 64);
    out.push_str(SIGNATURE_PREFIX);
    for byte in mac {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Verifies an `X-Supervisor-Signature` header value in constant time.
#[must_use]
pub fn verify_signature(
    secret: &WebhookSecret,
    timestamp: &Timestamp,
    body: &[u8],
    signature_header: &str,
) -> bool {
    let Some(hex_tag) = signature_header.strip_prefix(SIGNATURE_PREFIX) else {
        return false;
    };
    let Some(provided) = decode_hex_32(hex_tag) else {
        return false;
    };
    let mut signed_input = Vec::with_capacity(timestamp.as_str().len() + 1 + body.len());
    signed_input.extend_from_slice(timestamp.as_str().as_bytes());
    signed_input.push(b'.');
    signed_input.extend_from_slice(body);
    let expected = hmac_sha256(secret.as_bytes(), &signed_input);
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

fn sha256(input: &[u8]) -> [u8; 32] {
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while padded.len().rem_euclid(64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut state = INITIAL_HASH;

    for block in padded.as_chunks::<64>().0 {
        let mut schedule = [0_u32; 64];
        for (word, bytes) in schedule.iter_mut().take(16).zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let w15 = schedule.get(i - 15).copied().unwrap_or(0);
            let w2 = schedule.get(i - 2).copied().unwrap_or(0);
            let w16 = schedule.get(i - 16).copied().unwrap_or(0);
            let w7 = schedule.get(i - 7).copied().unwrap_or(0);
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            if let Some(slot) = schedule.get_mut(i) {
                *slot = w16.wrapping_add(s0).wrapping_add(w7).wrapping_add(s1);
            }
        }

        let [
            mut reg_a,
            mut reg_b,
            mut reg_c,
            mut reg_d,
            mut reg_e,
            mut reg_f,
            mut reg_g,
            mut reg_h,
        ] = state;
        for (&word, &round_k) in schedule.iter().zip(K.iter()) {
            let s1 = reg_e.rotate_right(6) ^ reg_e.rotate_right(11) ^ reg_e.rotate_right(25);
            let ch = (reg_e & reg_f) ^ ((!reg_e) & reg_g);
            let temp1 = reg_h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(round_k)
                .wrapping_add(word);
            let s0 = reg_a.rotate_right(2) ^ reg_a.rotate_right(13) ^ reg_a.rotate_right(22);
            let maj = (reg_a & reg_b) ^ (reg_a & reg_c) ^ (reg_b & reg_c);
            let temp2 = s0.wrapping_add(maj);

            reg_h = reg_g;
            reg_g = reg_f;
            reg_f = reg_e;
            reg_e = reg_d.wrapping_add(temp1);
            reg_d = reg_c;
            reg_c = reg_b;
            reg_b = reg_a;
            reg_a = temp1.wrapping_add(temp2);
        }

        let delta = [reg_a, reg_b, reg_c, reg_d, reg_e, reg_f, reg_g, reg_h];
        for (slot, add) in state.iter_mut().zip(delta) {
            *slot = slot.wrapping_add(add);
        }
    }

    let mut out = [0_u8; 32];
    for (slot, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *slot = word.to_be_bytes();
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::hmac_sha256;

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
