// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded 10-series metrics history ring buffer and little-endian binary codec (`M7.6`).
//!
//! Wire format matches `uccd/inc/MetricsHistoryStore.hpp` for full D-Bus compatibility:
//! per non-empty series: `u8 metric_id`, `u32 count`, `count * (i64 timestamp_ms, f64 value)`.

use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use std::collections::VecDeque;
use std::sync::RwLock;
use thiserror::Error;

/// Maximum per-series count accepted by the binary decoder to guard against OOM on corrupt payloads.
const MAX_DECODE_POINTS_PER_SERIES: usize = MAX_POINTS_PER_SERIES;

/// Maximum total points across all series accepted in one binary decode call.
const MAX_DECODE_TOTAL_POINTS: usize = MetricId::COUNT * MAX_POINTS_PER_SERIES;

/// Maximum bounded sample count retained in memory per series.
pub const MAX_POINTS_PER_SERIES: usize = 10_000;

/// Identifiers for the 10 hardware monitor time series matching `MetricId` in C++.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetricId {
    CpuTemp = 0,
    CpuFanDuty = 1,
    CpuPower = 2,
    CpuFrequency = 3,
    GpuTemp = 4,
    GpuFanDuty = 5,
    GpuPower = 6,
    GpuFrequency = 7,
    GpuVramFrequency = 8,
    GpuCoreVoltage = 9,
}

impl MetricId {
    pub const COUNT: usize = 10;

    pub const ALL: [Self; Self::COUNT] = [
        Self::CpuTemp,
        Self::CpuFanDuty,
        Self::CpuPower,
        Self::CpuFrequency,
        Self::GpuTemp,
        Self::GpuFanDuty,
        Self::GpuPower,
        Self::GpuFrequency,
        Self::GpuVramFrequency,
        Self::GpuCoreVoltage,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::CpuTemp => "cpuTemp",
            Self::CpuFanDuty => "cpuFanDuty",
            Self::CpuPower => "cpuPower",
            Self::CpuFrequency => "cpuFrequency",
            Self::GpuTemp => "gpuTemp",
            Self::GpuFanDuty => "gpuFanDuty",
            Self::GpuPower => "gpuPower",
            Self::GpuFrequency => "gpuFrequency",
            Self::GpuVramFrequency => "gpuVramFrequency",
            Self::GpuCoreVoltage => "gpuCoreVoltage",
        }
    }
}

impl TryFrom<u8> for MetricId {
    type Error = HistoryCodecError;

    fn try_from(val: u8) -> Result<Self, Self::Error> {
        match val {
            0 => Ok(Self::CpuTemp),
            1 => Ok(Self::CpuFanDuty),
            2 => Ok(Self::CpuPower),
            3 => Ok(Self::CpuFrequency),
            4 => Ok(Self::GpuTemp),
            5 => Ok(Self::GpuFanDuty),
            6 => Ok(Self::GpuPower),
            7 => Ok(Self::GpuFrequency),
            8 => Ok(Self::GpuVramFrequency),
            9 => Ok(Self::GpuCoreVoltage),
            other => Err(HistoryCodecError::UnknownMetricId(other)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetricDataPoint {
    pub timestamp_ms: i64,
    pub value: f64,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum HistoryCodecError {
    #[error("Unknown metric ID in history payload: {0}")]
    UnknownMetricId(u8),
    #[error("Duplicate metric ID in history payload: {0}")]
    DuplicateMetricId(u8),
    #[error("Truncated history block header")]
    TruncatedHeader,
    #[error("Truncated payload for metric {metric_id}: expected {expected_bytes} bytes, got {remaining_bytes}")]
    TruncatedPayload {
        metric_id: u8,
        expected_bytes: usize,
        remaining_bytes: usize,
    },
    #[error("Sample count overflow or exceeds bound: {0}")]
    CountOverflow(u32),
    #[error("Non-finite floating point value in history payload for metric {metric_id} at index {index}")]
    NonFiniteValue { metric_id: u8, index: usize },
}

struct HistoryInner {
    buffers: [VecDeque<MetricDataPoint>; MetricId::COUNT],
    horizon_ms: i64,
}

struct SeriesSlice<'a> {
    buf: &'a VecDeque<MetricDataPoint>,
    start: usize,
}

impl Serialize for SeriesSlice<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = self.buf.len().saturating_sub(self.start);
        let mut seq = serializer.serialize_seq(Some(len))?;
        let (front, back) = self.buf.as_slices();
        if self.start < front.len() {
            for pt in &front[self.start..] {
                seq.serialize_element(&(pt.timestamp_ms, pt.value))?;
            }
            for pt in back {
                seq.serialize_element(&(pt.timestamp_ms, pt.value))?;
            }
        } else {
            let back_start = self.start - front.len();
            if back_start < back.len() {
                for pt in &back[back_start..] {
                    seq.serialize_element(&(pt.timestamp_ms, pt.value))?;
                }
            }
        }
        seq.end()
    }
}

struct HistoryJsonView<'a> {
    buffers: &'a [VecDeque<MetricDataPoint>; MetricId::COUNT],
    starts: [usize; MetricId::COUNT],
    non_empty_series: usize,
}

impl Serialize for HistoryJsonView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.non_empty_series))?;
        for id in MetricId::ALL {
            let idx = id as usize;
            let buf = &self.buffers[idx];
            let start = self.starts[idx];
            if start < buf.len() {
                map.serialize_entry(id.name(), &SeriesSlice { buf, start })?;
            }
        }
        map.end()
    }
}

/// Thread-safe bounded history store for all 10 hardware metrics (`M7.6`).
pub struct MetricsHistoryStore {
    inner: RwLock<HistoryInner>,
}

impl Default for MetricsHistoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsHistoryStore {
    pub const DEFAULT_HORIZON_S: i32 = 1800;
    pub const MIN_HORIZON_S: i32 = 60;
    pub const MAX_HORIZON_S: i32 = 7200;

    pub fn new() -> Self {
        Self {
            inner: RwLock::new(HistoryInner {
                buffers: std::array::from_fn(|_| VecDeque::new()),
                horizon_ms: i64::from(Self::DEFAULT_HORIZON_S) * 1000,
            }),
        }
    }

    pub fn set_horizon_seconds(&self, seconds: i32) {
        let clamped = seconds.clamp(Self::MIN_HORIZON_S, Self::MAX_HORIZON_S);
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let horizon_ms = i64::from(clamped) * 1000;
        inner.horizon_ms = horizon_ms;
        for buf in &mut inner.buffers {
            if let Some(newest_ts) = buf.back().map(|p| p.timestamp_ms) {
                let cutoff = newest_ts.saturating_sub(horizon_ms);
                while buf.front().is_some_and(|p| p.timestamp_ms < cutoff) {
                    buf.pop_front();
                }
            }
        }
    }

    pub fn horizon_seconds(&self) -> i32 {
        (self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .horizon_ms
            / 1000) as i32
    }

    fn push_into_buf(
        buf: &mut VecDeque<MetricDataPoint>,
        horizon_ms: i64,
        timestamp_ms: i64,
        value: f64,
    ) {
        if !value.is_finite() {
            return;
        }
        let pt = MetricDataPoint {
            timestamp_ms,
            value,
        };
        if let Some(last) = buf.back() {
            if last.timestamp_ms <= timestamp_ms {
                buf.push_back(pt);
            } else if last.timestamp_ms.saturating_sub(timestamp_ms) > horizon_ms {
                // Drop stale/corrupted samples older than the active horizon so a single
                // backward timestamp jump cannot wipe live history.
                return;
            } else {
                // Bound out-of-order insertion to the last `MAX_OUT_OF_ORDER_TAIL_SCAN` samples
                // so deep backward timestamps cannot trigger O(N) shifts under `RwLock::write()`.
                const MAX_OUT_OF_ORDER_TAIL_SCAN: usize = 64;
                let tail_start = buf.len().saturating_sub(MAX_OUT_OF_ORDER_TAIL_SCAN);
                if tail_start > 0 && buf[tail_start - 1].timestamp_ms > timestamp_ms {
                    return;
                }
                let mut pos = buf.len();
                while pos > tail_start && buf[pos - 1].timestamp_ms > timestamp_ms {
                    pos -= 1;
                }
                buf.insert(pos, pt);
            }
        } else {
            buf.push_back(pt);
        }
        let newest_ts = buf.back().map_or(timestamp_ms, |p| p.timestamp_ms);
        let cutoff = newest_ts.saturating_sub(horizon_ms);
        while buf.front().is_some_and(|p| p.timestamp_ms < cutoff) {
            buf.pop_front();
        }
        while buf.len() > MAX_POINTS_PER_SERIES {
            buf.pop_front();
        }
    }

    /// Pushes a finite sample maintaining chronological order by `timestamp_ms`, and evicts
    /// points older than `(newest_timestamp_ms - horizon_ms)` or exceeding [`MAX_POINTS_PER_SERIES`].
    /// Non-finite values are silently dropped.
    pub fn push(&self, id: MetricId, timestamp_ms: i64, value: f64) {
        if !value.is_finite() {
            return;
        }
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let horizon_ms = inner.horizon_ms;
        Self::push_into_buf(
            &mut inner.buffers[id as usize],
            horizon_ms,
            timestamp_ms,
            value,
        );
    }

    /// Pushes a batch of `(MetricId, timestamp_ms, value)` samples under a single write lock,
    /// maintaining chronological order and horizon/capacity eviction per series.
    /// Non-finite values are silently dropped.
    pub fn push_batch(&self, samples: &[(MetricId, i64, f64)]) {
        if samples.is_empty() {
            return;
        }
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let horizon_ms = inner.horizon_ms;
        for &(id, timestamp_ms, value) in samples {
            Self::push_into_buf(
                &mut inner.buffers[id as usize],
                horizon_ms,
                timestamp_ms,
                value,
            );
        }
    }

    /// Serializes points with `timestamp_ms >= since_ms` matching C++ `querySinceJSON`.
    pub fn query_since_json(&self, since_ms: i64) -> String {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut starts = [0usize; MetricId::COUNT];
        let mut non_empty_series = 0usize;
        let mut total_points = 0usize;
        for id in MetricId::ALL {
            let idx = id as usize;
            let buf = &inner.buffers[idx];
            let start = buf.partition_point(|pt| pt.timestamp_ms < since_ms);
            starts[idx] = start;
            if start < buf.len() {
                non_empty_series += 1;
                total_points += buf.len() - start;
            }
        }
        let est_cap = 2 + non_empty_series * 24 + total_points * 24;
        let mut buf = Vec::with_capacity(est_cap);
        let view = HistoryJsonView {
            buffers: &inner.buffers,
            starts,
            non_empty_series,
        };
        if serde_json::to_writer(&mut buf, &view).is_ok() {
            String::from_utf8(buf).unwrap_or_else(|_| "{}".to_string())
        } else {
            "{}".to_string()
        }
    }

    /// Serializes points with `timestamp_ms >= since_ms` into C++ `MetricsHistoryStore` binary format.
    pub fn query_since_binary(&self, since_ms: i64) -> Vec<u8> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut slices = [(0usize, 0usize); MetricId::COUNT];
        let mut total_bytes = 0usize;

        for id in MetricId::ALL {
            let idx = id as usize;
            let buf = &inner.buffers[idx];
            if buf.is_empty() {
                continue;
            }
            let slice_start = buf.partition_point(|pt| pt.timestamp_ms < since_ms);
            let count = buf.len().saturating_sub(slice_start);
            if count > 0 {
                slices[idx] = (slice_start, count);
                total_bytes += 5 + count * 16;
            }
        }

        let mut out = Vec::with_capacity(total_bytes);
        let write_slice = |out: &mut Vec<u8>, pts: &[MetricDataPoint]| {
            let mut rec = [0u8; 16];
            for pt in pts {
                rec[..8].copy_from_slice(&pt.timestamp_ms.to_le_bytes());
                rec[8..].copy_from_slice(&pt.value.to_le_bytes());
                out.extend_from_slice(&rec);
            }
        };
        for id in MetricId::ALL {
            let idx = id as usize;
            let (slice_start, count) = slices[idx];
            if count == 0 {
                continue;
            }
            let buf = &inner.buffers[idx];
            out.push(id as u8);
            out.extend_from_slice(&(count as u32).to_le_bytes());
            let (front, back) = buf.as_slices();
            if slice_start < front.len() {
                write_slice(&mut out, &front[slice_start..]);
                write_slice(&mut out, back);
            } else {
                let back_start = slice_start - front.len();
                if back_start < back.len() {
                    write_slice(&mut out, &back[back_start..]);
                }
            }
        }

        out
    }
}

/// Fail-closed decoder for `MetricsHistoryStore::query_since_binary` payloads (`M7.6`).
pub fn decode_history_binary(
    bytes: &[u8],
) -> Result<Vec<(MetricId, Vec<MetricDataPoint>)>, HistoryCodecError> {
    let mut series = Vec::new();
    let mut seen = [false; MetricId::COUNT];
    let mut total_points = 0usize;
    let mut offset = 0usize;

    while offset < bytes.len() {
        if bytes.len() - offset < 5 {
            return Err(HistoryCodecError::TruncatedHeader);
        }
        let raw_id = bytes[offset];
        let metric_id = MetricId::try_from(raw_id)?;
        if seen[metric_id as usize] {
            return Err(HistoryCodecError::DuplicateMetricId(raw_id));
        }
        seen[metric_id as usize] = true;

        let count_bytes: [u8; 4] = bytes[offset + 1..offset + 5]
            .try_into()
            .map_err(|_| HistoryCodecError::TruncatedHeader)?;
        let count_u32 = u32::from_le_bytes(count_bytes);
        offset += 5;

        let count = count_u32 as usize;
        if count > MAX_DECODE_POINTS_PER_SERIES
            || total_points
                .checked_add(count)
                .is_none_or(|t| t > MAX_DECODE_TOTAL_POINTS)
        {
            return Err(HistoryCodecError::CountOverflow(count_u32));
        }
        total_points += count;

        let expected_bytes = count
            .checked_mul(16)
            .ok_or(HistoryCodecError::CountOverflow(count_u32))?;
        let remaining = bytes.len() - offset;
        if remaining < expected_bytes {
            return Err(HistoryCodecError::TruncatedPayload {
                metric_id: raw_id,
                expected_bytes,
                remaining_bytes: remaining,
            });
        }

        let mut points = Vec::with_capacity(count);
        for (idx, chunk) in bytes[offset..offset + expected_bytes]
            .as_chunks::<16>()
            .0
            .iter()
            .enumerate()
        {
            let ts = i64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            let val = f64::from_le_bytes([
                chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14],
                chunk[15],
            ]);
            if !val.is_finite() {
                return Err(HistoryCodecError::NonFiniteValue {
                    metric_id: raw_id,
                    index: idx,
                });
            }
            points.push(MetricDataPoint {
                timestamp_ms: ts,
                value: val,
            });
        }
        offset += expected_bytes;
        series.push((metric_id, points));
    }

    Ok(series)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_order_insert_bounded_to_tail_window() {
        let store = MetricsHistoryStore::new();
        for i in 0..100i64 {
            store.push(MetricId::CpuTemp, (i + 1) * 1000, i as f64);
        }
        // Within 64-sample tail window: accepted in chronological order.
        store.push(MetricId::CpuTemp, 95_500, 99.5);
        // Deeper than 64-sample tail window: dropped to avoid O(N) shift under write lock.
        store.push(MetricId::CpuTemp, 10_500, 10.5);

        let json = store.query_since_json(0);
        assert!(json.contains("95500"));
        assert!(!json.contains("10500"));
    }
}
