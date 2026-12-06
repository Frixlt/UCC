// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded per-principal and global FIFO idempotency cache for `ActionExecutor` (`M16 §4.3`, `C06`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use ucc_contracts::{ActionError, ActionErrorCode, ActionOutcome, ActionPayload, LeaseSpec};

/// Bounded per-principal idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_PER_PRINCIPAL: usize = 64;
/// Bounded global idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_GLOBAL: usize = 512;

#[derive(Clone)]
pub(crate) enum IdempotencyEntry {
    InFlight {
        request_digest: [u8; 32],
    },
    Completed {
        request_digest: [u8; 32],
        outcome: ActionOutcome,
    },
}

#[derive(Default)]
pub(crate) struct IdempotencyCache {
    next_seq: u64,
    in_flight_global: usize,
    waiters: usize,
    in_flight_per_principal: HashMap<Arc<str>, usize>,
    entries: HashMap<Arc<str>, HashMap<Arc<str>, IdempotencyEntry>>,
    global_order: BTreeMap<u64, (Arc<str>, Arc<str>)>,
    per_principal_order: HashMap<Arc<str>, BTreeMap<u64, Arc<str>>>,
}

impl IdempotencyCache {
    #[inline]
    pub(crate) fn inc_waiters(&mut self) {
        self.waiters = self.waiters.saturating_add(1);
    }

    #[inline]
    pub(crate) fn dec_waiters(&mut self) {
        self.waiters = self.waiters.saturating_sub(1);
    }

    #[inline]
    pub(crate) fn has_waiters(&self) -> bool {
        self.waiters > 0
    }

    pub(crate) fn get(&self, principal: &str, key: &str) -> Option<&IdempotencyEntry> {
        self.entries.get(principal)?.get(key)
    }

    pub(crate) fn reserve_in_flight(
        &mut self,
        principal: &str,
        key: String,
        request_digest: [u8; 32],
    ) -> Result<(Arc<str>, Arc<str>), ActionError> {
        if self
            .entries
            .get(principal)
            .is_some_and(|m| m.contains_key(key.as_str()))
        {
            return Err(ActionError::non_retryable(
                ActionErrorCode::IdempotencyConflict,
                "idempotency key already exists in cache",
            ));
        }
        if self.in_flight_global >= MAX_IDEMPOTENCY_GLOBAL {
            return Err(ActionError::retryable(
                ActionErrorCode::QueueFull,
                "global in-flight idempotency reservation limit reached",
            ));
        }
        let p_in_flight = self
            .in_flight_per_principal
            .get(principal)
            .copied()
            .unwrap_or(0);
        if p_in_flight >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
            return Err(ActionError::retryable(
                ActionErrorCode::QueueFull,
                "per-principal in-flight idempotency reservation limit reached",
            ));
        }
        while p_in_flight
            + self
                .per_principal_order
                .get(principal)
                .map_or(0, BTreeMap::len)
            >= MAX_IDEMPOTENCY_PER_PRINCIPAL
        {
            let Some(p_order) = self.per_principal_order.get_mut(principal) else {
                break;
            };
            let Some((old_seq, old_key)) = p_order.pop_first() else {
                break;
            };
            if p_order.is_empty() {
                self.per_principal_order.remove(principal);
            }
            self.global_order.remove(&old_seq);
            let prune_p = if let Some(map) = self.entries.get_mut(principal) {
                map.remove(old_key.as_ref());
                map.is_empty()
            } else {
                false
            };
            if prune_p {
                self.entries.remove(principal);
            }
        }
        while self.in_flight_global + self.global_order.len() >= MAX_IDEMPOTENCY_GLOBAL {
            let Some((old_seq, (old_principal, old_key))) = self.global_order.pop_first() else {
                break;
            };
            let prune_entries = if let Some(map) = self.entries.get_mut(old_principal.as_ref()) {
                map.remove(old_key.as_ref());
                map.is_empty()
            } else {
                false
            };
            if prune_entries {
                self.entries.remove(old_principal.as_ref());
            }
            let prune_order =
                if let Some(p_order) = self.per_principal_order.get_mut(old_principal.as_ref()) {
                    p_order.remove(&old_seq);
                    p_order.is_empty()
                } else {
                    false
                };
            if prune_order {
                self.per_principal_order.remove(old_principal.as_ref());
            }
        }
        let principal_arc = self
            .entries
            .get_key_value(principal)
            .map(|(k, _)| k)
            .map_or_else(|| Arc::from(principal), Arc::clone);
        let key_arc: Arc<str> = Arc::from(key);
        self.in_flight_global += 1;
        *self
            .in_flight_per_principal
            .entry(Arc::clone(&principal_arc))
            .or_insert(0) += 1;
        self.entries
            .entry(Arc::clone(&principal_arc))
            .or_default()
            .insert(
                Arc::clone(&key_arc),
                IdempotencyEntry::InFlight { request_digest },
            );
        Ok((principal_arc, key_arc))
    }

    fn dec_in_flight(&mut self, principal: &str) {
        self.in_flight_global = self.in_flight_global.saturating_sub(1);
        let remove_p = if let Some(cnt) = self.in_flight_per_principal.get_mut(principal) {
            *cnt = cnt.saturating_sub(1);
            *cnt == 0
        } else {
            false
        };
        if remove_p {
            self.in_flight_per_principal.remove(principal);
        }
    }

    pub(crate) fn abort_in_flight(&mut self, principal: &str, key: &str) {
        let mut removed_in_flight = false;
        let should_prune = if let Some(map) = self.entries.get_mut(principal) {
            if matches!(map.get(key), Some(IdempotencyEntry::InFlight { .. })) {
                map.remove(key);
                removed_in_flight = true;
            }
            map.is_empty()
        } else {
            false
        };
        if removed_in_flight {
            self.dec_in_flight(principal);
        }
        if should_prune {
            self.entries.remove(principal);
        }
    }

    /// Commits a completed outcome with strict O(log N) per-principal & global FIFO eviction.
    pub(crate) fn commit_completed(
        &mut self,
        principal: Arc<str>,
        key: Arc<str>,
        outcome: ActionOutcome,
    ) {
        if !matches!(
            self.entries
                .get(principal.as_ref())
                .and_then(|map| map.get(key.as_ref())),
            Some(IdempotencyEntry::InFlight { .. })
        ) {
            return;
        }
        self.dec_in_flight(principal.as_ref());

        if let Some(p_order) = self.per_principal_order.get_mut(principal.as_ref()) {
            while p_order.len() >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
                if let Some((old_seq, old_key)) = p_order.pop_first() {
                    self.global_order.remove(&old_seq);
                    if let Some(map) = self.entries.get_mut(principal.as_ref()) {
                        map.remove(old_key.as_ref());
                    }
                }
            }
        }

        while self.global_order.len() >= MAX_IDEMPOTENCY_GLOBAL {
            let Some((old_seq, (old_principal, old_key))) = self.global_order.pop_first() else {
                break;
            };
            let prune_entries = if let Some(map) = self.entries.get_mut(old_principal.as_ref()) {
                map.remove(old_key.as_ref());
                map.is_empty()
            } else {
                false
            };
            if prune_entries {
                self.entries.remove(old_principal.as_ref());
            }
            let prune_order =
                if let Some(p_order) = self.per_principal_order.get_mut(old_principal.as_ref()) {
                    p_order.remove(&old_seq);
                    p_order.is_empty()
                } else {
                    false
                };
            if prune_order {
                self.per_principal_order.remove(old_principal.as_ref());
            }
        }

        let seq = self.next_seq;
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .expect("IdempotencyCache seq overflow");

        let Some(slot) = self
            .entries
            .get_mut(principal.as_ref())
            .and_then(|map| map.get_mut(key.as_ref()))
        else {
            return;
        };
        let request_digest = match slot {
            IdempotencyEntry::InFlight { request_digest } => *request_digest,
            IdempotencyEntry::Completed { .. } => return,
        };
        *slot = IdempotencyEntry::Completed {
            request_digest,
            outcome,
        };
        self.global_order
            .insert(seq, (Arc::clone(&principal), Arc::clone(&key)));
        self.per_principal_order
            .entry(principal)
            .or_default()
            .insert(seq, key);
    }
}

/// Streaming FIPS 180-4 SHA-256 hasher (zero dependencies, zero heap allocations).
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const INIT: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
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

    fn new() -> Self {
        Self {
            state: Self::INIT,
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&wi, &ki) in w.iter().zip(Self::K.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

impl std::io::Write for Sha256 {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn canonical_request_digest(
    payload: &ActionPayload,
    lease: &Option<LeaseSpec>,
) -> Result<[u8; 32], ActionError> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(&mut hasher, payload).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("failed to serialize action payload: {e}"),
        )
    })?;
    hasher.update(&[0x1f]);
    serde_json::to_writer(&mut hasher, lease).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("failed to serialize lease spec: {e}"),
        )
    })?;
    Ok(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::Sha256;

    #[test]
    fn sha256_matches_nist_vectors() {
        let hex = |bytes: [u8; 32]| {
            let mut s = String::with_capacity(64);
            for b in bytes {
                use std::fmt::Write;
                let _ = write!(&mut s, "{b:02x}");
            }
            s
        };
        let empty = Sha256::new().finalize();
        assert_eq!(
            hex(empty),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            hex(h.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut h2 = Sha256::new();
        h2.update(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            hex(h2.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }
}
