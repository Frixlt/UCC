// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic PRNG (SplitMix64 + Xorshift64*), property-test runner with shrinking,
//! and regression-seed parsing/recording.

use std::fmt::Debug;

/// Default minimum number of generated cases per property.
pub const DEFAULT_PROP_CASES: usize = 512;

/// Deterministic PRNG seeded via SplitMix64 and stepped via Xorshift64*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetRng {
    state: u64,
}

impl DetRng {
    /// Creates a new deterministic PRNG from a 64-bit seed using SplitMix64 mixing.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        let mixed = splitmix64(seed);
        Self {
            state: if mixed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                mixed
            },
        }
    }

    /// Generates the next `u64` via Xorshift64*.
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Generates a `u8`.
    pub fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }

    /// Generates a `u16`.
    pub fn next_u16(&mut self) -> u16 {
        (self.next_u64() >> 48) as u16
    }

    /// Generates a `u32`.
    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    /// Generates a `bool`.
    pub fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    /// Generates a `usize` in `[0, upper_exclusive)`.
    ///
    /// # Panics
    /// Panics if `upper_exclusive == 0`.
    pub fn gen_range_usize(&mut self, upper_exclusive: usize) -> usize {
        assert!(upper_exclusive > 0, "upper_exclusive must be > 0");
        (self.next_u64() % (upper_exclusive as u64)) as usize
    }

    /// Generates an inclusive `usize` in `[min, max]`.
    ///
    /// # Panics
    /// Panics if `min > max`.
    pub fn gen_inclusive_usize(&mut self, min: usize, max: usize) -> usize {
        assert!(min <= max, "min must be <= max");
        let span = max.wrapping_sub(min).wrapping_add(1);
        if span == 0 {
            return self.next_u64() as usize;
        }
        min + self.gen_range_usize(span)
    }

    /// Generates an inclusive `u16` in `[min, max]`.
    pub fn gen_inclusive_u16(&mut self, min: u16, max: u16) -> u16 {
        assert!(min <= max, "min must be <= max");
        let span = u32::from(max) - u32::from(min) + 1;
        min + ((self.next_u64() % u64::from(span)) as u16)
    }
}

/// SplitMix64 bijective mixer for high-quality seed initialization.
#[must_use]
pub const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Trait for values that can be deterministically shrunk to a minimal counterexample.
pub trait Shrink: Clone {
    /// Returns candidate simpler values derived from `self`.
    fn shrink(&self) -> Vec<Self>;

    /// Lazily visits candidate simpler values in deterministic order, stopping early
    /// when `visit` returns `true`.
    fn shrink_each(&self, visit: &mut dyn FnMut(Self) -> bool) {
        for cand in self.shrink() {
            if visit(cand) {
                return;
            }
        }
    }
}

impl Shrink for u8 {
    fn shrink(&self) -> Vec<Self> {
        if *self == 0 {
            return Vec::new();
        }
        let mut out = vec![0];
        let mut step = *self / 2;
        while step > 0 {
            let cand = *self - step;
            if cand != 0 && cand != *self && !out.contains(&cand) {
                out.push(cand);
            }
            step /= 2;
        }
        out
    }
}

impl Shrink for u16 {
    fn shrink(&self) -> Vec<Self> {
        if *self == 0 {
            return Vec::new();
        }
        let mut out = vec![0];
        let mut step = *self / 2;
        while step > 0 {
            let cand = *self - step;
            if cand != 0 && cand != *self && !out.contains(&cand) {
                out.push(cand);
            }
            step /= 2;
        }
        out
    }
}

impl<T: Shrink> Shrink for Vec<T> {
    fn shrink(&self) -> Vec<Self> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut candidates = Vec::new();
        // Delta-debugging: try halves first for rapid minimization.
        if self.len() >= 2 {
            let mid = self.len() / 2;
            candidates.push(self[..mid].to_vec());
            candidates.push(self[mid..].to_vec());
        }
        // Try dropping individual elements from the end and front.
        for idx in (0..self.len()).rev() {
            let mut v = self.clone();
            v.remove(idx);
            candidates.push(v);
        }
        // Try shrinking individual elements in place.
        for idx in 0..self.len() {
            for shrunk_elem in self[idx].shrink() {
                let mut v = self.clone();
                v[idx] = shrunk_elem;
                candidates.push(v);
            }
        }
        candidates
    }

    fn shrink_each(&self, visit: &mut dyn FnMut(Self) -> bool) {
        if self.is_empty() {
            return;
        }
        if self.len() >= 2 {
            let mid = self.len() / 2;
            if visit(self[..mid].to_vec()) {
                return;
            }
            if visit(self[mid..].to_vec()) {
                return;
            }
        }
        for idx in (0..self.len()).rev() {
            let mut v = Vec::with_capacity(self.len() - 1);
            v.extend_from_slice(&self[..idx]);
            v.extend_from_slice(&self[idx + 1..]);
            if visit(v) {
                return;
            }
        }
        for idx in 0..self.len() {
            let mut stopped = false;
            self[idx].shrink_each(&mut |shrunk_elem| {
                let mut v = self.clone();
                v[idx] = shrunk_elem;
                if visit(v) {
                    stopped = true;
                    true
                } else {
                    false
                }
            });
            if stopped {
                return;
            }
        }
    }
}

/// Configuration for running a deterministic property test.
#[derive(Debug, Clone, Copy)]
pub struct PropConfig {
    pub seed: u64,
    pub cases: usize,
    pub max_shrink_steps: usize,
}

impl PropConfig {
    #[must_use]
    pub const fn new(seed: u64, cases: usize) -> Self {
        Self {
            seed,
            cases,
            max_shrink_steps: 256,
        }
    }
}

/// Failure report containing both the original and minimized counterexample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropFailure<T> {
    pub case_index: usize,
    pub seed: u64,
    pub original_input: T,
    pub minimal_input: T,
    pub shrink_steps: usize,
    pub message: String,
}

/// Runs a property over `config.cases` generated inputs; on failure, shrinks the input
/// to a minimal failing counterexample.
pub fn run_property<T, G, P>(
    config: PropConfig,
    mut generator: G,
    mut property: P,
) -> Result<usize, PropFailure<T>>
where
    T: Shrink + Debug,
    G: FnMut(&mut DetRng) -> T,
    P: FnMut(&T) -> Result<(), String>,
{
    let mut rng = DetRng::new(config.seed);
    for case_index in 0..config.cases {
        let input = generator(&mut rng);
        if let Err(err_msg) = property(&input) {
            let (minimal_input, shrink_steps, minimal_msg) =
                shrink_counterexample(&input, err_msg, config.max_shrink_steps, &mut property);
            return Err(PropFailure {
                case_index,
                seed: config.seed,
                original_input: input,
                minimal_input,
                shrink_steps,
                message: minimal_msg,
            });
        }
    }
    Ok(config.cases)
}

/// Deterministically shrinks a failing input while preserving failure.
pub fn shrink_counterexample<T, P>(
    initial: &T,
    initial_msg: String,
    max_steps: usize,
    property: &mut P,
) -> (T, usize, String)
where
    T: Shrink,
    P: FnMut(&T) -> Result<(), String>,
{
    let mut best = initial.clone();
    let mut best_msg = initial_msg;
    let mut steps = 0;

    while steps < max_steps {
        let mut next_best: Option<(T, String)> = None;
        best.shrink_each(&mut |candidate| {
            if let Err(msg) = property(&candidate) {
                next_best = Some((candidate, msg));
                true
            } else {
                false
            }
        });
        if let Some((cand, msg)) = next_best {
            best = cand;
            best_msg = msg;
            steps += 1;
        } else {
            break;
        }
    }

    (best, steps, best_msg)
}

/// Parses regression seeds from a `proptest-regressions/` text file.
///
/// Format: lines of `<property_name> <hex_or_dec_seed>` ignoring `#` comments and blank lines.
pub fn parse_regression_seeds(contents: &str) -> Result<Vec<(String, u64)>, String> {
    let mut entries = Vec::new();
    for (idx, raw_line) in contents.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let name = parts
            .next()
            .ok_or_else(|| format!("line {line_no}: missing property name"))?;
        let seed_str = parts
            .next()
            .ok_or_else(|| format!("line {line_no}: missing seed for `{name}`"))?;
        if let Some(extra) = parts.next() {
            return Err(format!(
                "line {line_no}: unexpected trailing token `{extra}`"
            ));
        }
        let cleaned = seed_str.replace('_', "");
        let seed = if let Some(hex) = cleaned
            .strip_prefix("0x")
            .or_else(|| cleaned.strip_prefix("0X"))
        {
            u64::from_str_radix(hex, 16)
                .map_err(|e| format!("line {line_no}: invalid hex seed `{seed_str}`: {e}"))?
        } else {
            cleaned
                .parse::<u64>()
                .map_err(|e| format!("line {line_no}: invalid decimal seed `{seed_str}`: {e}"))?
        };
        entries.push((name.to_string(), seed));
    }
    Ok(entries)
}
