// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust deterministic IEEE-754 math, FIPS-180-4 SHA-256, and seeded PRNG.
//!
//! Avoids platform `libm`/glibc ULP drift and hardware FMA contraction so Mode A
//! simulations produce bit-identical `WorldSnapshot` digests across `x86_64` and `aarch64`.

use std::collections::BTreeMap;
use std::io;
use std::marker::PhantomData;

use serde::{Deserialize, Serialize};

const LN2_HI: f64 = f64::from_bits(0x3fe6_2e42_fee0_0000); // 6.93147180369123816490e-01
const LN2_LO: f64 = f64::from_bits(0x3dea_39ef_3579_3c76); // 1.90821492927058770002e-10
const INV_LN2: f64 = f64::from_bits(0x3ff7_1547_652b_82fe); // 1.44269504088896338700e+00
const SQRT2: f64 = f64::from_bits(0x3ff6_a09e_667f_3bcd); // 1.41421356237309514547e+00
const TWO_POW_53: f64 = 9_007_199_254_740_992.0; // 2^53: all IEEE-754 f64 with |x| >= 2^53 are even integers

/// Canonicalizes an `f64` for deterministic serialization and hashing:
/// maps `-0.0` to `+0.0` and all NaNs to a single canonical quiet NaN bit pattern.
#[inline]
pub fn canonicalize_f64(x: f64) -> f64 {
    if x == 0.0 {
        0.0
    } else if x.is_nan() {
        f64::from_bits(0x7ff8_0000_0000_0000)
    } else {
        x
    }
}

/// Serde serializer helper that canonicalizes an `f64` (`-0.0 -> +0.0`) and encodes
/// non-finite values (`NaN`, `+Inf`, `-Inf`) as distinct canonical strings so JSON
/// round-tripping and SHA-256 snapshot digests never collide or fail.
pub fn serialize_canonical_f64<S>(x: &f64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let v = canonicalize_f64(*x);
    if v.is_nan() {
        serializer.serialize_str("NaN")
    } else if v.is_infinite() {
        if v.is_sign_positive() {
            serializer.serialize_str("Infinity")
        } else {
            serializer.serialize_str("-Infinity")
        }
    } else {
        serializer.serialize_f64(v)
    }
}

/// Paired serde deserializer for [`serialize_canonical_f64`].
pub fn deserialize_canonical_f64<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct CanonicalF64Visitor;
    impl<'de> serde::de::Visitor<'de> for CanonicalF64Visitor {
        type Value = f64;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a finite f64 or canonical string NaN/Infinity/-Infinity")
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<f64, E> {
            Ok(canonicalize_f64(v))
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<f64, E> {
            Ok(canonicalize_f64(v as f64))
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<f64, E> {
            Ok(canonicalize_f64(v as f64))
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<f64, E> {
            match v {
                "NaN" => Ok(canonicalize_f64(f64::NAN)),
                "Infinity" => Ok(f64::INFINITY),
                "-Infinity" => Ok(f64::NEG_INFINITY),
                _ => Err(E::custom(format!("unexpected non-finite f64 token: {v}"))),
            }
        }
    }
    deserializer.deserialize_any(CanonicalF64Visitor)
}

/// Transparent wrapper providing canonical `f64` serde (`-0.0 -> +0.0`, `NaN`/`Infinity`/`-Infinity`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CanonicalF64(
    #[serde(
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub f64,
);

/// Serde serializer helper that canonicalizes `Option<f64>` without collapsing `Some(NaN/±Inf)` into `null`.
pub fn serialize_canonical_opt_f64<S>(x: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match x {
        Some(v) => serializer.serialize_some(&CanonicalF64(*v)),
        None => serializer.serialize_none(),
    }
}

/// Paired serde deserializer for [`serialize_canonical_opt_f64`].
pub fn deserialize_canonical_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<CanonicalF64>::deserialize(deserializer)?;
    Ok(opt.map(|c| c.0))
}

/// Deserializes a `BTreeMap` while failing closed on duplicate keys (no silent last-key-wins overwrite).
pub fn deserialize_unique_btreemap<'de, D, K, V>(
    deserializer: D,
) -> Result<BTreeMap<K, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    K: Deserialize<'de> + Ord,
    V: Deserialize<'de>,
{
    struct UniqueBTreeMapVisitor<K, V>(PhantomData<fn() -> (K, V)>);

    impl<'de, K, V> serde::de::Visitor<'de> for UniqueBTreeMapVisitor<K, V>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
    {
        type Value = BTreeMap<K, V>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map with unique keys")
        }

        fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut map = BTreeMap::new();
            while let Some((key, value)) = access.next_entry::<K, V>()? {
                if map.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom(
                        "duplicate key in canonical BTreeMap",
                    ));
                }
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(UniqueBTreeMapVisitor(PhantomData))
}

/// Exact multiplication by `2^k` using IEEE-754 exponent bit construction.
fn scale_pow2(mut val: f64, mut k: i32) -> f64 {
    if val == 0.0 || !val.is_finite() || k == 0 {
        return val;
    }
    // Split large shifts so each factor stays in normal IEEE-754 exponent range [-1022, 1023].
    while k > 1023 {
        val *= f64::from_bits((1023_u64 + 1023_u64) << 52);
        k -= 1023;
        if !val.is_finite() {
            return val;
        }
    }
    while k < -1022 {
        val *= f64::from_bits(1_u64 << 52); // 2^-1022
        k += 1022;
        if val == 0.0 {
            return 0.0;
        }
    }
    let factor = f64::from_bits(((k + 1023) as u64) << 52);
    val * factor
}

/// Deterministic pure-Rust IEEE-754 `exp(x)` without platform `libm` or FMA.
pub fn det_exp(x: f64) -> f64 {
    if x.is_nan() {
        return canonicalize_f64(f64::NAN);
    }
    if x == 0.0 {
        return 1.0;
    }
    if x > 709.782_712_893_384 {
        return f64::INFINITY;
    }
    if x < -745.133_219_101_941_2 {
        return 0.0;
    }

    // Range reduction: x = k * ln(2) + r, with |r| <= ln(2)/2.
    let kf = (x * INV_LN2 + if x >= 0.0 { 0.5 } else { -0.5 }) as i32;
    let kf_f64 = f64::from(kf);
    let r = (x - kf_f64 * LN2_HI) - kf_f64 * LN2_LO;

    // Degree-13 Horner polynomial for exp(r) on |r| <= 0.347 (error < 4e-18).
    let mut p = 1.0 / 6_227_020_800.0; // 1/13!
    p = p * r + 1.0 / 479_001_600.0; // 1/12!
    p = p * r + 1.0 / 39_916_800.0; // 1/11!
    p = p * r + 1.0 / 3_628_800.0; // 1/10!
    p = p * r + 1.0 / 362_880.0; // 1/9!
    p = p * r + 1.0 / 40_320.0; // 1/8!
    p = p * r + 1.0 / 5_040.0; // 1/7!
    p = p * r + 1.0 / 720.0; // 1/6!
    p = p * r + 1.0 / 120.0; // 1/5!
    p = p * r + 1.0 / 24.0; // 1/4!
    p = p * r + 1.0 / 6.0; // 1/3!
    p = p * r + 0.5; // 1/2!
    p = p * r + 1.0; // 1/1!
    p = p * r + 1.0; // 1/0!

    canonicalize_f64(scale_pow2(p, kf))
}

/// Deterministic pure-Rust IEEE-754 natural logarithm `ln(x)` without platform `libm`.
pub fn det_ln(mut x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return canonicalize_f64(f64::NAN);
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x.is_infinite() {
        return f64::INFINITY;
    }
    if x == 1.0 {
        return 0.0;
    }

    let mut k: i32 = 0;
    let mut bits = x.to_bits();
    let mut exp_bits = ((bits >> 52) & 0x7ff) as i32;
    if exp_bits == 0 {
        // Subnormal: scale up by 2^54.
        x *= f64::from_bits((54_u64 + 1023_u64) << 52);
        k -= 54;
        bits = x.to_bits();
        exp_bits = ((bits >> 52) & 0x7ff) as i32;
    }
    k += exp_bits - 1023;

    // Extract mantissa m in [1.0, 2.0).
    let mut m = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | (1023_u64 << 52));
    if m > SQRT2 {
        m *= 0.5;
        k += 1;
    }

    // ln(m) = 2 * u * sum_{j=0}^{8} u^{2j} / (2j + 1), |u| <= 0.17157.
    let u = (m - 1.0) / (m + 1.0);
    let u2 = u * u;
    let mut poly = 1.0 / 17.0;
    poly = poly * u2 + 1.0 / 15.0;
    poly = poly * u2 + 1.0 / 13.0;
    poly = poly * u2 + 1.0 / 11.0;
    poly = poly * u2 + 1.0 / 9.0;
    poly = poly * u2 + 1.0 / 7.0;
    poly = poly * u2 + 1.0 / 5.0;
    poly = poly * u2 + 1.0 / 3.0;
    poly = poly * u2 + 1.0;
    let ln_m = 2.0 * u * poly;

    let kf = f64::from(k);
    canonicalize_f64(kf * LN2_HI + (ln_m + kf * LN2_LO))
}

/// Deterministic pure-Rust IEEE-754 `pow(base, exp)` without platform `libm`.
pub fn det_pow(base: f64, exp: f64) -> f64 {
    if exp == 0.0 {
        return 1.0;
    }
    if base == 1.0 {
        return 1.0;
    }
    if base.is_nan() || exp.is_nan() {
        return canonicalize_f64(f64::NAN);
    }
    if base == 0.0 {
        if exp > 0.0 {
            return 0.0;
        }
        // IEEE-754-2008 §9.2.1: pow(-0.0, y) = -Infinity when y is a finite negative odd integer.
        if base.is_sign_negative() && exp.is_finite() {
            let truncated = exp.trunc();
            let is_odd = (exp - truncated).abs() == 0.0
                && truncated.abs() < TWO_POW_53
                && ((truncated as i64) & 1 != 0);
            if is_odd {
                return f64::NEG_INFINITY;
            }
        }
        return f64::INFINITY;
    }
    if base < 0.0 {
        if exp.is_infinite() {
            if base == -1.0 {
                return 1.0;
            }
            let gt_one = base.abs() > 1.0;
            return if gt_one == exp.is_sign_positive() {
                f64::INFINITY
            } else {
                0.0
            };
        }
        // Only integer exponents are real-valued for finite negative bases;
        // for -Inf base with non-integer finite exponent, IEEE-754 defines +Inf (exp>0) or 0.0 (exp<0).
        let truncated = exp.trunc();
        if (exp - truncated).abs() > 0.0 {
            if base == f64::NEG_INFINITY {
                return if exp > 0.0 { f64::INFINITY } else { 0.0 };
            }
            return canonicalize_f64(f64::NAN);
        }
        let mag = det_exp(exp * det_ln(-base));
        // Every IEEE-754 f64 with |exp| >= 2^53 has ULP >= 2, so it is guaranteed even.
        // Avoid saturating `truncated as i64` which would clamp large even floats to i64::MAX (odd).
        let is_odd = if truncated.abs() >= TWO_POW_53 {
            false
        } else {
            (truncated as i64) & 1 != 0
        };
        return canonicalize_f64(if is_odd { -mag } else { mag });
    }
    canonicalize_f64(det_exp(exp * det_ln(base)))
}

// ============================================================================
// Pure-Rust FIPS-180-4 SHA-256 (Streaming + One-Shot)
// ============================================================================

const SHA256_K: [u32; 64] = [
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

const SHA256_INIT: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, word) in w.iter_mut().enumerate().take(16) {
        let j = i * 4;
        *word = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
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
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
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

/// Streaming FIPS-180-4 SHA-256 hasher implementing `std::io::Write` with zero heap allocations.
#[derive(Debug, Clone)]
pub struct Sha256Hasher {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    pub const fn new() -> Self {
        Self {
            state: SHA256_INIT,
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    /// Feeds `data` into the streaming SHA-256 state.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        let avail = 64 - self.buf_len;
        if data.len() < avail {
            self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
            self.buf_len += data.len();
            return;
        }

        if self.buf_len > 0 {
            self.buf[self.buf_len..64].copy_from_slice(&data[..avail]);
            sha256_compress(&mut self.state, &self.buf);
            self.buf_len = 0;
            data = &data[avail..];
        }

        let (chunks, rem) = data.as_chunks::<64>();
        for block in chunks {
            sha256_compress(&mut self.state, block);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    /// Finalizes the streaming digest and returns the 32-byte FIPS-180-4 SHA-256 output.
    pub fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            sha256_compress(&mut self.state, &self.buf);
            self.buf.fill(0);
        } else {
            self.buf[self.buf_len..56].fill(0);
        }
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        sha256_compress(&mut self.state, &self.buf);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

impl io::Write for Sha256Hasher {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    #[inline]
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.update(buf);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Computes a FIPS-180-4 SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256Hasher::new();
    hasher.update(data);
    hasher.finalize()
}

/// Encodes a 32-byte digest as a lowercase 64-character hexadecimal string.
pub fn digest_to_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Computes a lowercase hex FIPS-180-4 SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    digest_to_hex(&sha256(data))
}

// ============================================================================
// Deterministic Seeded PRNG (SplitMix64)
// ============================================================================

/// Serializable deterministic SplitMix64 PRNG keyed by `(seed, stream_label)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetRng {
    pub state: u64,
    pub calls: u64,
}

impl DetRng {
    /// Derives a deterministic stream from a root seed and a stable ASCII label
    /// using streaming SHA-256 (0 heap allocations).
    pub fn from_seed_and_label(seed: u64, label: &str) -> Self {
        let mut hasher = Sha256Hasher::new();
        hasher.update(&seed.to_le_bytes());
        hasher.update(label.as_bytes());
        let digest = hasher.finalize();
        let initial = u64::from_le_bytes([
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
        ]);
        Self {
            state: initial,
            calls: 0,
        }
    }

    /// Generates the next deterministic `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.calls = self.calls.saturating_add(1);
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Generates a deterministic `f64` uniformly in `[0.0, 1.0)`.
    pub fn next_unit_f64(&mut self) -> f64 {
        let v = self.next_u64() >> 11; // 53 bits of precision
        (v as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

#[cfg(test)]
mod tests {
    use super::det_pow;

    #[test]
    fn rc_a3_22_det_pow_negative_zero_odd_negative_exp_returns_neg_infinity() {
        assert_eq!(det_pow(-0.0, -1.0), f64::NEG_INFINITY);
        assert_eq!(det_pow(-0.0, -3.0), f64::NEG_INFINITY);
        assert_eq!(det_pow(-0.0, -2.0), f64::INFINITY);
        assert_eq!(det_pow(-0.0, -1.5), f64::INFINITY);
        assert_eq!(det_pow(-0.0, f64::NEG_INFINITY), f64::INFINITY);
        assert_eq!(det_pow(0.0, -1.0), f64::INFINITY);
        assert_eq!(det_pow(-0.0, 1.0).to_bits(), 0.0f64.to_bits());
    }
}
