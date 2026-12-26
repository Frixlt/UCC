// SPDX-License-Identifier: GPL-3.0-or-later
//! Legacy D-Bus JSON DTO serialization for discrete and integrated GPU telemetry.

use crate::telemetry::gpu::{DGpuSnapshot, IGpuSnapshot};
use serde_json::{json, Value};

#[inline]
fn finite_or_sentinel(v: Option<f64>) -> f64 {
    v.filter(|x| x.is_finite()).unwrap_or(-1.0)
}

#[derive(serde::Serialize)]
struct DGpuLegacyDto<'a> {
    vendor: &'static str,
    #[serde(rename = "isSleeping")]
    is_sleeping: bool,
    #[serde(rename = "d0MetricsUsage")]
    d0_metrics_usage: bool,
    temp: f64,
    #[serde(rename = "hotspotTemp", skip_serializing_if = "Option::is_none")]
    hotspot_temp: Option<u32>,
    #[serde(rename = "vramTemp", skip_serializing_if = "Option::is_none")]
    vram_temp: Option<u32>,
    #[serde(rename = "coreFrequency")]
    core_frequency: f64,
    #[serde(rename = "maxCoreFrequency")]
    max_core_frequency: f64,
    #[serde(rename = "vramFrequency")]
    vram_frequency: f64,
    #[serde(rename = "powerDraw")]
    power_draw: f64,
    #[serde(rename = "maxPowerLimit")]
    max_power_limit: f64,
    #[serde(rename = "enforcedPowerLimit")]
    enforced_power_limit: f64,
    #[serde(rename = "computeUtilPct")]
    compute_util_pct: i64,
    #[serde(rename = "memoryUtilPct")]
    memory_util_pct: i64,
    #[serde(rename = "vramUsedMiB")]
    vram_used_mib: i64,
    #[serde(rename = "vramTotalMiB")]
    vram_total_mib: i64,
    #[serde(rename = "perfLimitReason")]
    perf_limit_reason: &'a str,
    #[serde(rename = "encoderUtilPct")]
    encoder_util_pct: i64,
    #[serde(rename = "decoderUtilPct")]
    decoder_util_pct: i64,
    #[serde(rename = "currentPstate")]
    current_pstate: i64,
    #[serde(rename = "grClockOffsetMHz")]
    gr_clock_offset_mhz: i64,
    #[serde(rename = "memClockOffsetMHz")]
    mem_clock_offset_mhz: i64,
    #[serde(rename = "coreVoltageMv")]
    core_voltage_mv: i64,
    #[serde(rename = "ctgpW", skip_serializing_if = "Option::is_none")]
    ctgp_w: Option<i32>,
    #[serde(rename = "dynamicBoostW", skip_serializing_if = "Option::is_none")]
    dynamic_boost_w: Option<i32>,
}

impl<'a> DGpuLegacyDto<'a> {
    fn from_snapshot(
        sample: &'a DGpuSnapshot,
        ctgp_w: Option<i32>,
        dynamic_boost_w: Option<i32>,
    ) -> Self {
        Self {
            vendor: sample.vendor.as_str(),
            is_sleeping: sample.is_sleeping,
            d0_metrics_usage: sample.d0_metrics_usage,
            temp: finite_or_sentinel(sample.temp_c),
            hotspot_temp: sample.hotspot_temp_c,
            vram_temp: sample.vram_temp_c,
            core_frequency: finite_or_sentinel(sample.core_freq_mhz),
            max_core_frequency: finite_or_sentinel(sample.max_core_freq_mhz),
            vram_frequency: finite_or_sentinel(sample.vram_freq_mhz),
            power_draw: finite_or_sentinel(sample.power_w),
            max_power_limit: finite_or_sentinel(sample.max_power_limit_w),
            enforced_power_limit: finite_or_sentinel(sample.enforced_power_limit_w),
            compute_util_pct: sample.compute_util_pct.map(i64::from).unwrap_or(-1),
            memory_util_pct: sample.memory_util_pct.map(i64::from).unwrap_or(-1),
            vram_used_mib: sample
                .vram_used_mib
                .and_then(|v| i64::try_from(v).ok())
                .unwrap_or(-1),
            vram_total_mib: sample
                .vram_total_mib
                .and_then(|v| i64::try_from(v).ok())
                .unwrap_or(-1),
            perf_limit_reason: sample.perf_limit_reason.as_deref().unwrap_or(""),
            encoder_util_pct: sample.encoder_util_pct.map(i64::from).unwrap_or(-1),
            decoder_util_pct: sample.decoder_util_pct.map(i64::from).unwrap_or(-1),
            current_pstate: sample.current_pstate.map(i64::from).unwrap_or(-1),
            gr_clock_offset_mhz: sample.gr_clock_offset_mhz.map(i64::from).unwrap_or(-999),
            mem_clock_offset_mhz: sample.mem_clock_offset_mhz.map(i64::from).unwrap_or(-999),
            core_voltage_mv: sample.core_voltage_mv.map(i64::from).unwrap_or(-1),
            ctgp_w,
            dynamic_boost_w,
        }
    }
}

#[derive(serde::Serialize)]
struct IGpuLegacyDto {
    vendor: &'static str,
    temp: f64,
    #[serde(rename = "coreFrequency")]
    core_frequency: f64,
    #[serde(rename = "maxCoreFrequency")]
    max_core_frequency: f64,
    #[serde(rename = "powerDraw")]
    power_draw: f64,
}

impl IGpuLegacyDto {
    fn from_snapshot(sample: &IGpuSnapshot) -> Self {
        Self {
            vendor: sample.vendor.as_str(),
            temp: finite_or_sentinel(sample.temp_c),
            core_frequency: finite_or_sentinel(sample.core_freq_mhz),
            max_core_frequency: finite_or_sentinel(sample.max_core_freq_mhz),
            power_draw: finite_or_sentinel(sample.power_w),
        }
    }
}

/// Converts [`DGpuSnapshot`] to legacy D-Bus JSON with exact C++ sentinel keys (`M7.4`, `M7-A07`).
pub fn dgpu_to_legacy_json(sample: &DGpuSnapshot) -> Value {
    serde_json::to_value(DGpuLegacyDto::from_snapshot(sample, None, None))
        .unwrap_or_else(|_| json!({}))
}

/// Serializes [`DGpuSnapshot`] directly to a legacy D-Bus JSON string without building an
/// intermediate `serde_json::Value` DOM, optionally attaching `ctgpW` and `dynamicBoostW`.
pub fn dgpu_to_legacy_json_string(
    sample: &DGpuSnapshot,
    ctgp_w: Option<i32>,
    dynamic_boost_w: Option<i32>,
) -> String {
    serde_json::to_string(&DGpuLegacyDto::from_snapshot(
        sample,
        ctgp_w,
        dynamic_boost_w,
    ))
    .unwrap_or_else(|_| "{}".to_string())
}

/// Converts [`IGpuSnapshot`] to legacy D-Bus JSON with `-1` sentinels strictly at the IPC boundary.
pub fn igpu_to_legacy_json(sample: &IGpuSnapshot) -> Value {
    serde_json::to_value(IGpuLegacyDto::from_snapshot(sample)).unwrap_or_else(|_| json!({}))
}

/// Serializes [`IGpuSnapshot`] directly to a legacy D-Bus JSON string without building an
/// intermediate `serde_json::Value` DOM.
pub fn igpu_to_legacy_json_string(sample: &IGpuSnapshot) -> String {
    serde_json::to_string(&IGpuLegacyDto::from_snapshot(sample))
        .unwrap_or_else(|_| "{}".to_string())
}
