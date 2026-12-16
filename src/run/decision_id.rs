use crate::state::EventId;
use crate::store::{DecisionId, DecisionKind, StoreError};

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

#[must_use]
pub fn sha256(input: &[u8]) -> [u8; 32] {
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
    use super::sha256;

    fn hex(bytes: [u8; 32]) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(64);
        for b in bytes {
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        assert_eq!(
            hex(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
