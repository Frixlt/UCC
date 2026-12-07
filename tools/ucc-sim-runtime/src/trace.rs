// SPDX-License-Identifier: GPL-3.0-or-later
//! Versioned `SimTrace` and opt-in `<= 256 KiB` Black-Box ring buffer (`STAND.TRACE`).
//!
//! Enforces:
//! - Strict memory bound: `BlackBoxRingBuffer` never exceeds `max_bytes <= BLACK_BOX_MAX_BYTES`
//!   (256 KiB), evicting oldest records FIFO on overflow and recording explicit [`TraceGapRecord`]s.
//! - Opt-in by default (`BlackBoxConfig::default().enabled == false`).
//! - Privacy separation (`TracePrivacyClass::PublicTelemetry` vs `RedactedPrivate`) so private
//!   payloads are excluded unless explicitly opted in (`C07`).
//! - Versioned canonical JSON export/import (`SIM_TRACE_SCHEMA_VERSION = 1`) with fail-closed
//!   schema validation (`C09`, `C11`).

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// Current version of the `SimTrace` wire/storage schema.
pub const SIM_TRACE_SCHEMA_VERSION: u32 = 1;

/// Estimated memory footprint of a single [`TraceGapRecord`] in bytes.
pub const GAP_RECORD_EST_BYTES: usize = 64;

/// Maximum number of retained gap metadata records for a given `max_bytes` budget.
/// Reserves at most 1/4 of `max_bytes` (capped at `256`, minimum `1` when `max_bytes >= 64`)
/// so `records + gaps` strictly fits inside `max_bytes <= BLACK_BOX_MAX_BYTES`.
#[must_use]
pub fn max_gaps_for(max_bytes: usize) -> usize {
    if max_bytes < GAP_RECORD_EST_BYTES {
        return 0;
    }
    (max_bytes / (GAP_RECORD_EST_BYTES * 4)).clamp(1, 256)
}

/// Hard upper bound for the opt-in Black-Box ring buffer (256 KiB per `STAND.TRACE`).
pub const BLACK_BOX_MAX_BYTES: usize = 256 * 1024;

/// Privacy classification for trace records (`STAND.TRACE-AC01`, `C07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TracePrivacyClass {
    /// Non-sensitive operational telemetry (temperatures, fan duties, verdicts, tx states).
    PublicTelemetry,
    /// Opt-in private/session-tagged record (dropped unless `include_private == true`).
    RedactedPrivate,
}

/// Reason a gap was recorded in the trace (`STAND.TRACE`, `C11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TraceGapKind {
    /// Oldest records were evicted because the `<= 256 KiB` Black-Box ring buffer overflowed.
    RingBufferEviction,
    /// A single record exceeded the configured Black-Box capacity and was dropped fail-closed.
    OversizedRecordDropped,
    /// Explicit clock discontinuity or suspend jump detected in the trace stream.
    ClockDiscontinuity,
    /// Collector dropped records due to backpressure.
    CollectorDropped,
}

/// Explicit gap marker recorded whenever trace continuity is broken (`STAND.TRACE-AC01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceGapRecord {
    pub seq: u64,
    pub boot_ns: u64,
    pub dropped_records: u64,
    pub dropped_bytes: usize,
    pub kind: TraceGapKind,
}

/// Single versioned event record stored inside `SimTrace` / `BlackBoxRingBuffer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimTraceRecord {
    pub seq: u64,
    pub boot_ns: u64,
    pub category: String,
    pub privacy: TracePrivacyClass,
    pub payload_json: String,
    pub approx_bytes: usize,
}

impl SimTraceRecord {
    /// Deterministic byte-size accounting used to enforce the `<= 256 KiB` memory ceiling.
    #[must_use]
    pub fn estimate_bytes(category: &str, payload_json: &str) -> usize {
        // Fixed struct header overhead (80 B on 64-bit) + string payloads.
        80usize
            .saturating_add(category.len())
            .saturating_add(payload_json.len())
    }
}

/// Configuration for the opt-in Black-Box ring buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlackBoxConfig {
    /// Opt-in flag (`false` by default — zero overhead unless enabled).
    pub enabled: bool,
    /// Maximum memory budget in bytes (clamped to `<= BLACK_BOX_MAX_BYTES` = 256 KiB).
    pub max_bytes: usize,
    /// Whether `RedactedPrivate` records are retained (`false` by default).
    pub include_private: bool,
}

impl Default for BlackBoxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_bytes: BLACK_BOX_MAX_BYTES,
            include_private: false,
        }
    }
}

impl BlackBoxConfig {
    /// Creates an enabled opt-in Black-Box configuration clamped to `<= 256 KiB`.
    #[must_use]
    pub fn enabled(max_bytes: usize, include_private: bool) -> Self {
        Self {
            enabled: true,
            max_bytes: max_bytes.min(BLACK_BOX_MAX_BYTES),
            include_private,
        }
    }
}

/// Bounded `<= 256 KiB` opt-in ring buffer that records explicit [`TraceGapRecord`]s on overflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlackBoxRingBuffer {
    config: BlackBoxConfig,
    records: VecDeque<SimTraceRecord>,
    gaps: Vec<TraceGapRecord>,
    used_bytes: usize,
    next_seq: u64,
    total_dropped_records: u64,
    total_dropped_bytes: usize,
    private_filtered_count: u64,
}

impl<'de> Deserialize<'de> for BlackBoxRingBuffer {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawBlackBoxRingBuffer {
            config: BlackBoxConfig,
            records: VecDeque<SimTraceRecord>,
            gaps: Vec<TraceGapRecord>,
            used_bytes: usize,
            next_seq: u64,
            total_dropped_records: u64,
            total_dropped_bytes: usize,
            private_filtered_count: u64,
        }
        let raw = RawBlackBoxRingBuffer::deserialize(deserializer)?;
        if raw.config.max_bytes > BLACK_BOX_MAX_BYTES {
            return Err(serde::de::Error::custom(format!(
                "BlackBoxRingBuffer max_bytes {} exceeds BLACK_BOX_MAX_BYTES ({BLACK_BOX_MAX_BYTES})",
                raw.config.max_bytes
            )));
        }
        if !raw.config.enabled && (!raw.records.is_empty() || !raw.gaps.is_empty()) {
            return Err(serde::de::Error::custom(
                "BlackBoxRingBuffer contains records or gaps while disabled",
            ));
        }
        if raw.gaps.len() > max_gaps_for(raw.config.max_bytes) {
            return Err(serde::de::Error::custom(
                "BlackBoxRingBuffer gap count exceeds configured budget",
            ));
        }
        let mut recomputed_used = 0usize;
        let mut prev_rec_seq: Option<u64> = None;
        for rec in &raw.records {
            if let Some(prev) = prev_rec_seq {
                if rec.seq <= prev {
                    return Err(serde::de::Error::custom(
                        "BlackBoxRingBuffer records are not strictly monotonic in seq",
                    ));
                }
            }
            prev_rec_seq = Some(rec.seq);
            if !raw.config.include_private && rec.privacy == TracePrivacyClass::RedactedPrivate {
                return Err(serde::de::Error::custom(
                    "BlackBoxRingBuffer contains RedactedPrivate record while include_private=false",
                ));
            }
            if serde_json::from_str::<serde::de::IgnoredAny>(&rec.payload_json).is_err() {
                return Err(serde::de::Error::custom(
                    "BlackBoxRingBuffer record payload_json is not valid JSON",
                ));
            }
            let est = SimTraceRecord::estimate_bytes(&rec.category, &rec.payload_json);
            if rec.approx_bytes != est {
                return Err(serde::de::Error::custom(
                    "BlackBoxRingBuffer record approx_bytes mismatch",
                ));
            }
            recomputed_used = recomputed_used.saturating_add(est);
        }
        let mut prev_gap_seq: Option<u64> = None;
        for gap in &raw.gaps {
            if let Some(prev) = prev_gap_seq {
                if gap.seq <= prev {
                    return Err(serde::de::Error::custom(
                        "BlackBoxRingBuffer gaps are not strictly monotonic in seq",
                    ));
                }
            }
            prev_gap_seq = Some(gap.seq);
        }
        // Verify records and gaps have disjoint seq sets (O(N + G) merge scan).
        let (mut ri, mut gi) = (0usize, 0usize);
        while ri < raw.records.len() && gi < raw.gaps.len() {
            match raw.records[ri].seq.cmp(&raw.gaps[gi].seq) {
                std::cmp::Ordering::Equal => {
                    return Err(serde::de::Error::custom(
                        "BlackBoxRingBuffer records and gaps share a duplicate seq",
                    ));
                }
                std::cmp::Ordering::Less => ri += 1,
                std::cmp::Ordering::Greater => gi += 1,
            }
        }
        let max_seq = match (prev_rec_seq, prev_gap_seq) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(m) = max_seq {
            if raw.next_seq <= m {
                return Err(serde::de::Error::custom(
                    "BlackBoxRingBuffer next_seq must strictly exceed max existing seq",
                ));
            }
        }
        let gap_bytes = raw.gaps.len().saturating_mul(GAP_RECORD_EST_BYTES);
        if recomputed_used != raw.used_bytes
            || recomputed_used.saturating_add(gap_bytes) > raw.config.max_bytes
        {
            return Err(serde::de::Error::custom(
                "BlackBoxRingBuffer used_bytes mismatch or exceeds max_bytes",
            ));
        }
        Ok(Self {
            config: raw.config,
            records: raw.records,
            gaps: raw.gaps,
            used_bytes: recomputed_used,
            next_seq: raw.next_seq,
            total_dropped_records: raw.total_dropped_records,
            total_dropped_bytes: raw.total_dropped_bytes,
            private_filtered_count: raw.private_filtered_count,
        })
    }
}

impl Default for BlackBoxRingBuffer {
    fn default() -> Self {
        Self::new(BlackBoxConfig::default())
    }
}

impl BlackBoxRingBuffer {
    /// Constructs a new `BlackBoxRingBuffer`, clamping `config.max_bytes` to `<= 256 KiB`.
    #[must_use]
    pub fn new(mut config: BlackBoxConfig) -> Self {
        config.max_bytes = config.max_bytes.min(BLACK_BOX_MAX_BYTES);
        Self {
            config,
            records: VecDeque::new(),
            gaps: Vec::new(),
            used_bytes: 0,
            next_seq: 0,
            total_dropped_records: 0,
            total_dropped_bytes: 0,
            private_filtered_count: 0,
        }
    }

    #[must_use]
    pub const fn config(&self) -> BlackBoxConfig {
        self.config
    }

    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    #[must_use]
    pub const fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.config.max_bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    #[must_use]
    pub fn gaps(&self) -> &[TraceGapRecord] {
        &self.gaps
    }

    #[must_use]
    pub const fn total_dropped_records(&self) -> u64 {
        self.total_dropped_records
    }

    #[must_use]
    pub const fn private_filtered_count(&self) -> u64 {
        self.private_filtered_count
    }

    /// Reconfigures the Black-Box buffer (clamping `max_bytes <= 256 KiB` and evicting if shrunk).
    pub fn reconfigure(&mut self, mut config: BlackBoxConfig, boot_ns: u64) {
        config.max_bytes = config.max_bytes.min(BLACK_BOX_MAX_BYTES);
        self.config = config;
        if !config.enabled {
            self.records.clear();
            self.gaps.clear();
            self.used_bytes = 0;
            return;
        }
        if !self.config.include_private {
            let used_bytes = &mut self.used_bytes;
            let private_filtered = &mut self.private_filtered_count;
            self.records.retain(|rec| {
                if rec.privacy == TracePrivacyClass::RedactedPrivate {
                    *used_bytes = used_bytes.saturating_sub(rec.approx_bytes);
                    *private_filtered = private_filtered.saturating_add(1);
                    false
                } else {
                    true
                }
            });
        }
        // Compact retained gaps down to the new max_bytes cap before computing record budget.
        let max_gaps = max_gaps_for(self.config.max_bytes);
        if self.gaps.len() > max_gaps {
            if max_gaps > 0 {
                let (kept, excess) = self.gaps.split_at_mut(max_gaps);
                if let Some(last) = kept.last_mut() {
                    for g in excess {
                        last.seq = g.seq;
                        last.boot_ns = g.boot_ns;
                        last.dropped_records =
                            last.dropped_records.saturating_add(g.dropped_records);
                        last.dropped_bytes = last.dropped_bytes.saturating_add(g.dropped_bytes);
                        last.kind = g.kind;
                    }
                }
            }
            self.gaps.truncate(max_gaps);
        }
        let record_budget = self.record_budget_bytes();
        let mut evicted_count = 0u64;
        let mut evicted_bytes = 0usize;
        while self.used_bytes > record_budget {
            if let Some(old) = self.records.pop_front() {
                self.used_bytes = self.used_bytes.saturating_sub(old.approx_bytes);
                evicted_count = evicted_count.saturating_add(1);
                evicted_bytes = evicted_bytes.saturating_add(old.approx_bytes);
            } else {
                self.used_bytes = 0;
                break;
            }
        }
        if evicted_count > 0 {
            self.record_gap(
                boot_ns,
                evicted_count,
                evicted_bytes,
                TraceGapKind::RingBufferEviction,
            );
        }
    }

    /// Records a trace entry if enabled and permitted by privacy settings.
    /// Returns `true` if stored, `false` if disabled, privacy-filtered, or oversized-dropped.
    pub fn push(
        &mut self,
        boot_ns: u64,
        category: impl Into<String>,
        privacy: TracePrivacyClass,
        payload_json: impl Into<String>,
    ) -> bool {
        if !self.config.enabled {
            return false;
        }
        if privacy == TracePrivacyClass::RedactedPrivate && !self.config.include_private {
            self.private_filtered_count = self.private_filtered_count.saturating_add(1);
            return false;
        }

        let payload_json = payload_json.into();
        if serde_json::from_str::<serde::de::IgnoredAny>(&payload_json).is_err() {
            return false;
        }
        self.push_validated_json(boot_ns, category.into(), privacy, payload_json)
    }

    pub(crate) fn push_serialized<T: Serialize>(
        &mut self,
        boot_ns: u64,
        category: impl Into<String>,
        privacy: TracePrivacyClass,
        payload: &T,
    ) -> bool {
        if !self.config.enabled {
            return false;
        }
        if privacy == TracePrivacyClass::RedactedPrivate && !self.config.include_private {
            self.private_filtered_count = self.private_filtered_count.saturating_add(1);
            return false;
        }
        let Ok(payload_json) = serde_json::to_string(payload) else {
            return false;
        };
        self.push_validated_json(boot_ns, category.into(), privacy, payload_json)
    }

    fn push_validated_json(
        &mut self,
        boot_ns: u64,
        mut category: String,
        privacy: TracePrivacyClass,
        mut payload_json: String,
    ) -> bool {
        let approx_bytes = SimTraceRecord::estimate_bytes(&category, &payload_json);

        let record_budget = self.record_budget_bytes();
        if approx_bytes > record_budget {
            self.record_gap(
                boot_ns,
                1,
                approx_bytes,
                TraceGapKind::OversizedRecordDropped,
            );
            return false;
        }

        let needs_eviction = self.used_bytes.saturating_add(approx_bytes) > record_budget;
        let required_seqs = if needs_eviction { 2 } else { 1 };
        if self.next_seq.checked_add(required_seqs).is_none() {
            return false;
        }
        if needs_eviction {
            let will_add_gap = self.gaps.len() < max_gaps_for(self.config.max_bytes);
            let target_budget = if will_add_gap {
                record_budget.saturating_sub(GAP_RECORD_EST_BYTES)
            } else {
                record_budget
            };
            if approx_bytes > target_budget {
                self.record_gap(
                    boot_ns,
                    1,
                    approx_bytes,
                    TraceGapKind::OversizedRecordDropped,
                );
                return false;
            }
            let mut evicted_count = 0u64;
            let mut evicted_bytes = 0usize;
            while self.used_bytes.saturating_add(approx_bytes) > target_budget {
                if let Some(old) = self.records.pop_front() {
                    self.used_bytes = self.used_bytes.saturating_sub(old.approx_bytes);
                    evicted_count = evicted_count.saturating_add(1);
                    evicted_bytes = evicted_bytes.saturating_add(old.approx_bytes);
                } else {
                    self.used_bytes = 0;
                    break;
                }
            }
            if evicted_count > 0 {
                self.record_gap(
                    boot_ns,
                    evicted_count,
                    evicted_bytes,
                    TraceGapKind::RingBufferEviction,
                );
            }
        }

        let Some(next_seq) = self.next_seq.checked_add(1) else {
            return false;
        };
        category.shrink_to_fit();
        payload_json.shrink_to_fit();
        let seq = self.next_seq;
        self.next_seq = next_seq;
        self.used_bytes = self.used_bytes.saturating_add(approx_bytes);
        self.records.push_back(SimTraceRecord {
            seq,
            boot_ns,
            category,
            privacy,
            payload_json,
            approx_bytes,
        });
        true
    }

    /// Remaining byte budget for `records` after reserving space for current `gaps` metadata.
    #[must_use]
    fn record_budget_bytes(&self) -> usize {
        let gap_bytes = self.gaps.len().saturating_mul(GAP_RECORD_EST_BYTES);
        self.config.max_bytes.saturating_sub(gap_bytes)
    }

    /// Explicitly records a non-eviction trace gap (e.g., clock jump or collector drop).
    pub fn record_gap(
        &mut self,
        boot_ns: u64,
        dropped_records: u64,
        dropped_bytes: usize,
        kind: TraceGapKind,
    ) {
        if !self.config.enabled {
            return;
        }
        let Some(next_seq) = self.next_seq.checked_add(1) else {
            return;
        };
        let seq = self.next_seq;
        self.next_seq = next_seq;
        self.total_dropped_records = self.total_dropped_records.saturating_add(dropped_records);
        self.total_dropped_bytes = self.total_dropped_bytes.saturating_add(dropped_bytes);
        // Hard-cap gap metadata log regardless of alternating TraceGapKind to uphold <= 256 KiB ceiling.
        let max_gaps = max_gaps_for(self.config.max_bytes);
        if max_gaps == 0 {
            return;
        }
        if self.gaps.len() >= max_gaps {
            if let Some(last) = self.gaps.last_mut() {
                last.seq = seq;
                last.boot_ns = boot_ns;
                last.dropped_records = last.dropped_records.saturating_add(dropped_records);
                last.dropped_bytes = last.dropped_bytes.saturating_add(dropped_bytes);
                last.kind = kind;
                return;
            }
        }
        self.gaps.push(TraceGapRecord {
            seq,
            boot_ns,
            dropped_records,
            dropped_bytes,
            kind,
        });
        // Re-enforce combined records + gaps <= max_bytes after pushing a new gap entry.
        let record_budget = self.record_budget_bytes();
        while self.used_bytes > record_budget {
            if let Some(old) = self.records.pop_front() {
                self.used_bytes = self.used_bytes.saturating_sub(old.approx_bytes);
                self.total_dropped_records = self.total_dropped_records.saturating_add(1);
                self.total_dropped_bytes =
                    self.total_dropped_bytes.saturating_add(old.approx_bytes);
                if let Some(last) = self.gaps.last_mut() {
                    last.dropped_records = last.dropped_records.saturating_add(1);
                    last.dropped_bytes = last.dropped_bytes.saturating_add(old.approx_bytes);
                }
            } else {
                self.used_bytes = 0;
                break;
            }
        }
    }

    /// Exports an immutable, versioned [`SimTrace`] snapshot of the current ring buffer.
    #[must_use]
    pub fn export_trace(&self, scenario_name: impl Into<String>) -> SimTrace {
        let mut records = Vec::with_capacity(self.records.len());
        let mut used_bytes = 0usize;
        for r in &self.records {
            if self.config.include_private || r.privacy != TracePrivacyClass::RedactedPrivate {
                used_bytes = used_bytes.saturating_add(r.approx_bytes);
                records.push(r.clone());
            }
        }
        SimTrace {
            schema_version: SIM_TRACE_SCHEMA_VERSION,
            scenario_name: scenario_name.into(),
            max_bytes: self.config.max_bytes,
            used_bytes,
            include_private: self.config.include_private,
            records,
            gaps: self.gaps.clone(),
        }
    }
}

/// Hard pre-parse byte cap for [`SimTrace::from_json`] to prevent DoS / memory exhaustion (HA3-10 / HA3-11).
pub const MAX_TRACE_JSON_BYTES: usize = 2 * 1024 * 1024;
/// Hard length cap for [`SimTrace::scenario_name`].
pub const MAX_SCENARIO_NAME_LEN: usize = 256;

/// Versioned, self-describing simulation trace artifact (`STAND.TRACE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimTrace {
    pub schema_version: u32,
    pub scenario_name: String,
    pub max_bytes: usize,
    pub used_bytes: usize,
    pub include_private: bool,
    pub records: Vec<SimTraceRecord>,
    pub gaps: Vec<TraceGapRecord>,
}

impl SimTrace {
    /// Returns `true` if any gap/eviction was recorded in this trace.
    #[must_use]
    pub fn has_gaps(&self) -> bool {
        !self.gaps.is_empty()
    }

    /// Serializes the trace to deterministic canonical JSON.
    pub fn to_canonical_json(&self) -> Result<String, String> {
        let cap = self
            .used_bytes
            .min(BLACK_BOX_MAX_BYTES)
            .saturating_add(self.gaps.len().min(256).saturating_mul(128))
            .saturating_add(256);
        let mut buf = Vec::with_capacity(cap);
        serde_json::to_writer(&mut buf, self)
            .map_err(|e| format!("SimTrace serialization failed: {e}"))?;
        String::from_utf8(buf).map_err(|e| format!("SimTrace UTF-8 conversion failed: {e}"))
    }

    /// Fail-closed deserialization validating `schema_version == SIM_TRACE_SCHEMA_VERSION`
    /// and `max_bytes <= BLACK_BOX_MAX_BYTES`.
    pub fn from_json(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_TRACE_JSON_BYTES {
            return Err(format!(
                "SimTrace JSON payload {} bytes exceeds hard ceiling {MAX_TRACE_JSON_BYTES} bytes",
                raw.len()
            ));
        }
        let trace: Self = serde_json::from_str(raw)
            .map_err(|e| format!("SimTrace deserialization failed: {e}"))?;
        if trace.scenario_name.len() > MAX_SCENARIO_NAME_LEN {
            return Err(format!(
                "SimTrace scenario_name length {} exceeds ceiling {MAX_SCENARIO_NAME_LEN}",
                trace.scenario_name.len()
            ));
        }
        let mut prev_seq: Option<u64> = None;
        for rec in &trace.records {
            if let Some(prev) = prev_seq {
                if rec.seq <= prev {
                    return Err(format!(
                        "SimTrace records are not strictly monotonic in seq: {} after {}",
                        rec.seq, prev
                    ));
                }
            }
            prev_seq = Some(rec.seq);
        }
        let mut prev_gap_seq: Option<u64> = None;
        for gap in &trace.gaps {
            if let Some(prev) = prev_gap_seq {
                if gap.seq <= prev {
                    return Err(format!(
                        "SimTrace gaps are not strictly monotonic in seq: {} after {}",
                        gap.seq, prev
                    ));
                }
            }
            prev_gap_seq = Some(gap.seq);
        }
        let (mut ri, mut gi) = (0usize, 0usize);
        while ri < trace.records.len() && gi < trace.gaps.len() {
            match trace.records[ri].seq.cmp(&trace.gaps[gi].seq) {
                std::cmp::Ordering::Equal => {
                    return Err(format!(
                        "SimTrace records and gaps share duplicate seq {}",
                        trace.records[ri].seq
                    ));
                }
                std::cmp::Ordering::Less => ri += 1,
                std::cmp::Ordering::Greater => gi += 1,
            }
        }
        if trace.schema_version != SIM_TRACE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported SimTrace schema_version {} (expected {SIM_TRACE_SCHEMA_VERSION})",
                trace.schema_version
            ));
        }
        if trace.max_bytes > BLACK_BOX_MAX_BYTES {
            return Err(format!(
                "SimTrace max_bytes {} exceeds hard ceiling {BLACK_BOX_MAX_BYTES}",
                trace.max_bytes
            ));
        }
        if trace.used_bytes > trace.max_bytes {
            return Err(format!(
                "SimTrace used_bytes {} exceeds max_bytes {}",
                trace.used_bytes, trace.max_bytes
            ));
        }
        let max_gaps = max_gaps_for(trace.max_bytes);
        if trace.gaps.len() > max_gaps {
            return Err(format!(
                "SimTrace gaps count {} exceeds hard cap {max_gaps} for max_bytes {}",
                trace.gaps.len(),
                trace.max_bytes
            ));
        }
        if !trace.include_private
            && trace
                .records
                .iter()
                .any(|r| r.privacy == TracePrivacyClass::RedactedPrivate)
        {
            return Err(
                "SimTrace with include_private=false must not contain RedactedPrivate records"
                    .to_owned(),
            );
        }
        let mut computed_bytes = 0usize;
        for rec in &trace.records {
            if serde_json::from_str::<serde::de::IgnoredAny>(&rec.payload_json).is_err() {
                return Err(format!(
                    "SimTrace record seq {} has invalid payload_json",
                    rec.seq
                ));
            }
            let expected = SimTraceRecord::estimate_bytes(&rec.category, &rec.payload_json);
            if rec.approx_bytes != expected {
                return Err(format!(
                    "SimTrace record seq {} approx_bytes {} != expected {expected}",
                    rec.seq, rec.approx_bytes
                ));
            }
            computed_bytes = computed_bytes.saturating_add(expected);
        }
        let gap_bytes = trace.gaps.len().saturating_mul(GAP_RECORD_EST_BYTES);
        if computed_bytes != trace.used_bytes
            || computed_bytes.saturating_add(gap_bytes) > trace.max_bytes
        {
            return Err(format!(
                "SimTrace computed bytes {computed_bytes} + gap_bytes {gap_bytes} inconsistent with used_bytes {} / max_bytes {}",
                trace.used_bytes, trace.max_bytes
            ));
        }
        Ok(trace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_box_is_opt_in_and_filters_private_by_default() {
        let mut bb = BlackBoxRingBuffer::default();
        assert!(!bb.is_enabled());
        assert!(!bb.push(
            1_000,
            "thermal",
            TracePrivacyClass::PublicTelemetry,
            r#"{"temp":50}"#
        ));
        assert!(bb.is_empty());

        let mut bb_pub = BlackBoxRingBuffer::new(BlackBoxConfig::enabled(4096, false));
        assert!(bb_pub.push(
            1_000,
            "thermal",
            TracePrivacyClass::PublicTelemetry,
            r#"{"temp":50}"#
        ));
        assert!(!bb_pub.push(
            2_000,
            "session",
            TracePrivacyClass::RedactedPrivate,
            r#"{"user":"secret"}"#
        ));
        assert_eq!(bb_pub.len(), 1);
        assert_eq!(bb_pub.private_filtered_count(), 1);
    }

    #[test]
    fn black_box_enforces_256kib_cap_and_records_trace_gap_on_overflow() {
        // Clamping above 256 KiB must clamp strictly to BLACK_BOX_MAX_BYTES.
        let cfg = BlackBoxConfig::enabled(1024 * 1024, false);
        assert_eq!(cfg.max_bytes, BLACK_BOX_MAX_BYTES);

        // Small cap to trigger deterministic FIFO eviction and TraceGap recording.
        let mut bb = BlackBoxRingBuffer::new(BlackBoxConfig::enabled(512, false));
        let payload = format!(r#"{{"pad":"{}"}}"#, "x".repeat(108));
        for i in 0..10u64 {
            assert!(bb.push(
                i * 1_000,
                "tick",
                TracePrivacyClass::PublicTelemetry,
                payload.clone()
            ));
            assert!(bb.used_bytes() <= 512);
        }
        assert!(!bb.gaps().is_empty());
        assert!(bb
            .gaps()
            .iter()
            .any(|g| g.kind == TraceGapKind::RingBufferEviction));
        assert!(bb.total_dropped_records() > 0);

        let trace = bb.export_trace("overflow-test");
        assert!(trace.has_gaps());
        let json = trace.to_canonical_json().unwrap();
        let parsed = SimTrace::from_json(&json).unwrap();
        assert_eq!(parsed, trace);

        // Wrong schema_version must fail closed.
        let bad_json = json.replace(r#""schema_version":1"#, r#""schema_version":99"#);
        assert!(SimTrace::from_json(&bad_json).is_err());
    }

    #[test]
    fn black_box_reconfigure_purges_private_caps_alternating_gaps_and_validates_from_json() {
        let mut bb = BlackBoxRingBuffer::new(BlackBoxConfig::enabled(4096, true));
        assert!(bb.push(100, "pub", TracePrivacyClass::PublicTelemetry, r#"{"k":1}"#));
        assert!(bb.push(
            200,
            "priv",
            TracePrivacyClass::RedactedPrivate,
            r#"{"secret":1}"#
        ));
        assert_eq!(bb.len(), 2);
        bb.reconfigure(BlackBoxConfig::enabled(4096, false), 300);
        assert_eq!(bb.len(), 1);
        let exported = bb.export_trace("purge");
        assert!(!exported.include_private);
        assert!(exported
            .records
            .iter()
            .all(|r| r.privacy != TracePrivacyClass::RedactedPrivate));
        assert!(SimTrace::from_json(&exported.to_canonical_json().unwrap()).is_ok());

        assert!(!bb.push(400, "bad", TracePrivacyClass::PublicTelemetry, "not-json"));

        let mut bb_small = BlackBoxRingBuffer::new(BlackBoxConfig::enabled(512, false));
        let ok_payload = format!(r#"{{"v":"{}"}}"#, "a".repeat(80));
        let big_payload = format!(r#"{{"v":"{}"}}"#, "b".repeat(600));
        for i in 0..400u64 {
            let _ = bb_small.push(
                i * 2,
                "ok",
                TracePrivacyClass::PublicTelemetry,
                ok_payload.clone(),
            );
            let _ = bb_small.push(
                i * 2 + 1,
                "big",
                TracePrivacyClass::PublicTelemetry,
                big_payload.clone(),
            );
        }
        let expected_small_cap = max_gaps_for(512);
        assert!(bb_small.gaps().len() <= expected_small_cap);
        assert!(bb_small.used_bytes() + bb_small.gaps().len() * GAP_RECORD_EST_BYTES <= 512);

        // Shrinking a large buffer with many gaps must compact gaps down to new cap.
        let mut bb_shrink =
            BlackBoxRingBuffer::new(BlackBoxConfig::enabled(BLACK_BOX_MAX_BYTES, false));
        for i in 0..300u64 {
            bb_shrink.record_gap(i, 1, 64, TraceGapKind::CollectorDropped);
        }
        assert_eq!(bb_shrink.gaps().len(), 256);
        bb_shrink.reconfigure(BlackBoxConfig::enabled(512, false), 999);
        assert!(bb_shrink.gaps().len() <= max_gaps_for(512));
        let shrunk_trace = bb_shrink.export_trace("shrunk");
        assert!(SimTrace::from_json(&shrunk_trace.to_canonical_json().unwrap()).is_ok());

        let mut forged = exported.clone();
        forged.used_bytes = 0;
        assert!(SimTrace::from_json(&forged.to_canonical_json().unwrap()).is_err());

        let mut leaked = exported;
        leaked.records[0].privacy = TracePrivacyClass::RedactedPrivate;
        assert!(SimTrace::from_json(&leaked.to_canonical_json().unwrap()).is_err());

        bb_small.reconfigure(BlackBoxConfig::default(), 999);
        assert!(bb_small.is_empty());
        assert!(bb_small.gaps().is_empty());
        bb_small.record_gap(1000, 1, 64, TraceGapKind::CollectorDropped);
        assert!(bb_small.gaps().is_empty());

        // Exact-boundary FIFO eviction must still satisfy records + gaps <= max_bytes and SimTrace::from_json.
        let mut bb_exact = BlackBoxRingBuffer::new(BlackBoxConfig::enabled(512, false));
        let rec_180 = format!(r#"{{"p":"{}"}}"#, "x".repeat(100));
        for i in 0..10u64 {
            let _ = bb_exact.push(
                i * 10,
                "exact",
                TracePrivacyClass::PublicTelemetry,
                rec_180.clone(),
            );
            assert!(bb_exact.used_bytes() + bb_exact.gaps().len() * GAP_RECORD_EST_BYTES <= 512);
            let tr = bb_exact.export_trace("exact");
            assert!(SimTrace::from_json(&tr.to_canonical_json().unwrap()).is_ok());
        }

        // Tiny max_bytes < 64 B must never push a 64 B gap and must round-trip cleanly.
        let mut bb_tiny = BlackBoxRingBuffer::new(BlackBoxConfig::enabled(32, false));
        assert!(!bb_tiny.push(1, "t", TracePrivacyClass::PublicTelemetry, r#"{"a":1}"#));
        assert!(bb_tiny.gaps().is_empty());
        assert!(
            SimTrace::from_json(&bb_tiny.export_trace("tiny").to_canonical_json().unwrap()).is_ok()
        );
    }
}
